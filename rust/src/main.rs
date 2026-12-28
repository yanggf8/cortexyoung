//! CLI dispatch with clap; `--help`/`-h`/`help` are side-effect free.

use clap::{CommandFactory, Parser, Subcommand};
use cort::ast_grep::{assert_ast_grep_version, resolve_ast_grep_bin};
use cort::coverage;
use cort::db::{
    cache_dir, db_path_for, delete_project, ensure_schema, list_projects, open_db, project_id_for,
    project_root_for_path, with_busy_retry, Db, ProjectEntry, SqliteErrorCode, WithBusyRetryError,
};
use cort::errors::CortError;
use cort::gate::{self, GateConfig};
use cort::impact::{impact_command, DEFAULT_DEPTH};
use cort::incremental::{incremental_index, RebuildPolicy};
use cort::indexer::{
    canonicalize_root, full_index, git_head_of, status_of, CanonicalRoot, IndexError,
};
use cort::render::{parse_format, render, render_error, ErrorOutput, Format};
use cort::settings;
use cort::settings_kimi;
use cort::settings_toml;
use cort::staleness::compute_stale;
use cort::usage::{self, CommandRecord};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

// `hook-suggest` is here so its rows are recorded under their own name rather than `_unknown`:
// whether the harness hook fires, and whether a fire is followed by an `impact` call, is the one
// measurement that has a numerator -- and since the thin trigger landed the row says only that a
// fire happened, so that pairing is now read from the rows rather than inferred from a verdict.
// It is not a verb anyone types.
const KNOWN_COMMANDS: [&str; 31] = [
    "index",
    "status",
    "projects",
    "delete",
    "impact",
    "usage",
    "memory",
    "question",
    "remind",
    "afk",
    "role",
    "snap",
    "zoneout",
    "zonein",
    "sleep",
    "handoff",
    "wake",
    "measure",
    "hook-suggest",
    "hook-refresh",
    "hook-recall",
    "hook-remind",
    "hook-wake",
    "hook-snap",
    "hook-sleep",
    "hook-continue",
    "hook-gate",
    "hook-install",
    "internal-shim",
    "internal-ast-grep",
    "internal-manifest-keys",
];

fn usage_value() -> Value {
    json!({
        "usage": "cort <command> [options]",
        "commands": {
            "index": "cort index [root] [--incremental]",
            "status": "cort status [root]",
            "projects": "cort projects [--verdict]",
            "delete": "cort delete [root]",
            "impact": "cort impact --symbol <name> [--depth <n>] [--coverage] [-f json|lean]",
            "usage": "cort usage [days] [-f json|lean]",
            "memory": "cort memory <configure|import-config|record|globalize|resolve|recall|status|list|check|promote|archive|drop|restore|mark-wrong|use|parent|tag|lifecycle|review|notes|alias> [options]",
            "question": "cort question <add|list|answer|close> [options]  (questions for the human, kept per repo in the memory database; cort question --help lists each verb)",
            "role": "cort role <define|undefine|show|assign|unassign|claim|release|renew|who> [options]  (roles, placement and leases per repo in the memory database; cort role --help lists each verb)",
            "snap": "cort snap [--role R] [--session S] [--item <text>]... [--probe <cmd>]... [--until <date|text>]...  (records this session's working set, replacing its previous snap; --session defaults to CORT_SESSION and --role to the held role, else (none); --probe and --until are parallel lists applied to --item by index: a list needs exactly one entry per --item, an empty entry means that item gets none, and a snap with no --item carries the previous snap's items forward)",
            "zoneout": "cort zoneout [--session S] [--doing <text>] [--next <text>] [--promised <text>]... [--waiting <text>]... [--clear] [--root P] [-f json|lean]  (writes this session's working-state note, replacing the whole note; --session defaults to CORT_SESSION; each text is at most 280 bytes, never blank, with at most 8 texts in all; --clear removes the note and cannot be combined with a field; the note also rides in one seed event, held role or (none))",
            "zonein": "cort zonein [--session S] [--root P] [-f json|lean]  (prints this session's note and open background work after a compact, with their liveness and any pending board messages; --session defaults to CORT_SESSION; read-only)",
            "sleep": "cort sleep [--role R] [--session S] [--item <text>]... --status <done|handed_over|abandoned|unhandled>... [--probe <cmd>]... [--until <date|text>]... [--why <text>]...  (the session ends and releases every lease it holds; --session defaults to CORT_SESSION and --role to the held role, else (none); --status needs one entry per --item and --probe, --until and --why, when given, need one each (an empty entry skips an item); handed_over/unhandled items stay open for the next session, done/abandoned close)",
            "handoff": "cort handoff <list|adopt|drop> [options]  (open items across a role's sessions, kept per repo in the memory database; item ids are <event id>:<n> with the event id as a unique prefix of at least 8 characters; cort handoff --help lists each verb)",
            "wake": "cort wake [--session S] [--role R [--claim]] [--source startup|resume|clear|compact] [--root P] [-f json|lean] | cort wake <check add|check remove|check list|trust|run-checks> [options]  (prints the wake brief — read-only unless --role and --claim are both given — and manages startup checks; cort wake --help lists each verb)",
            "remind": "cort remind <add|list|show|defer|close|edit|wake|note rm> [options]  (dated tasks that surface at session start from the day before, or from a time of day, kept per repo in the memory database; cort remind --help lists each verb)",
            "afk": "cort afk <on|off|status> [options]  (whether the supervisor is away, one fleet-wide record in the memory database, not per project; cort afk --help lists each verb)",
            "measure": "cort measure <configure|show|record|collect|health|status|cron|report> [options]  (uploads start at 2026-10-28 00:00 Taiwan time; collect: scan and upload the batch; --background appends at most one result to measure.log (none when skipped_busy) without stdout; health: observe recently used indexes and write local index_health_log, reading indexes only, with no network; --background appends the result to measure.log without stdout; status: read local collection state, -f json|lean; cron: manual install or removal of the legacy entry, no longer installed automatically; hook kick is the only automatic collection trigger; command_log and index_health_log keep uploaded rows 90 days and rows not yet uploaded 180 days, pruned when a new command is recorded; rows still not uploaded after 180 days are deleted and counted in measure status (pruned_unuploaded_rows) and measure.log)",
            "hook-suggest": "cort hook-suggest  (PreToolUse hook: records one fire row, kicks collection, and relays a configured gate's deny; not a verb to type)",
            "hook-refresh": "cort hook-refresh  (PostToolUse hook: refreshes an existing index and records private-memory save classification; outputs {}; nudge removed 2026-12-07; not a verb to type)",
            "hook-recall": "cort hook-recall --harness <h>  (SessionStart hook: reads the shared memory database; not a verb to type)",
            "hook-remind": "cort hook-remind --harness <h>  (UserPromptSubmit hook: shows reminders from the local snapshot that entered their window since last shown, the stale-note nudge, and, while the supervisor is AFK, that they may be back; no network; not a verb to type)",
            "hook-wake": "cort hook-wake --harness <h>  (SessionStart hook: claims or renews this session's role lease and prints the bounded wake brief from the shared database; not a verb to type)",
            "hook-snap": "cort hook-snap --harness <h>  (PreCompact hook: seeds open background work locally and in the shared database (one seed event, held role or (none)), writes one zero-item snap when snap items are due, and prints the summary instructions (or nothing when there is no note and no open work); a dispatched run writes no database event; not a verb to type)",
            "hook-sleep": "cort hook-sleep --harness <h>  (SessionEnd hook: sleeps unhandled snap, note and seed items, releases held leases, and outputs {}; a dispatched run writes no handoff event; not a verb to type)",
            "hook-continue": "cort hook-continue --harness <h>  (PostCompact hook, manual only: when this session's local note names a next step, prints a notice on stderr and exits 2, which wakes the idle session; otherwise silent, exit 0; not a verb to type)",
            "hook-gate": "cort hook-gate <set [--timeout-ms N] -- <argv...>|clear|status [-f json|lean]>",
            "hook-install": "cort hook-install [--all|--settings <path>] [--event pre|post|session|prompt|wake|snap|sleep] [--command <cmd>] [--remove|--status]  (installer-invoked hook wiring; not a verb to type)",
            "internal-shim": "cort internal-shim --cort-home <dir>  (installer-invoked: renders the $BIN_DIR/cort shim for a CORT_HOME; not a verb to type)",
            "internal-ast-grep": "cort internal-ast-grep  (installer-invoked: prints the pinned ast-grep release and its checksums as lean TSV; not a verb to type)",
            "internal-manifest-keys": "cort internal-manifest-keys  (installer-invoked: prints known and legacy manifest keys as lean TSV; not a verb to type)",
        },
        "env": {
            "CORT_CACHE_DIR": "where indexes live (default ~/.cache/cortex-ng)",
            "CORT_ZONEIN_BOARD_TIMEOUT_MS": "board call timeout in milliseconds (default 4000; unset, invalid or 0 uses default; capped by wake's remaining deadline, manual calls at 10000)",
            "CORT_AFK_DOT_RETURN": "set to 0 to opt out of the explicit `.` AFK return (a lone `.` then counts only as may-be-back)",
        },
        "note": "Commands read the project at the cwd unless they take a root argument.",
    })
}

/// The memory verbs take more options than the one line `usage_value` gives `memory`, so they get
/// their own usage. It is rendered from `MemoryArgs` rather than written out, so a verb or option
/// cannot be added to the parser without appearing here. clap's own `render_usage` folds every
/// optional argument into `[OPTIONS]`, which hides exactly the options a caller is looking for.
fn memory_usage_value() -> Value {
    verbs_usage_value(
        MemoryArgs::command(),
        "cort memory",
        "Commands read the project at --root (default: the cwd). resolve is an alias for record with repeated --supersedes. record --scope global writes a lesson every project reads; shape its claim: Lesson: <what happened>. Evidence: <concrete number, file or observation>. Why it recurred: <the cause that let it happen twice>. Rule: <the transferable imperative>. review enumerates the whole system (every enabled component, each entry once); the scores it and list show are display-only (score_basis=unmeasured) and enforce no threshold; explicit recall ranks by the same scores below its term-match keys, but they filter nothing. Cite an entry you relied on with cort memory use <id8>.",
    )
}

/// `cort question --help`, rendered from `QuestionArgs` as the memory usage is from `MemoryArgs`.
fn question_usage_value() -> Value {
    verbs_usage_value(
        QuestionArgs::command(),
        "cort question",
        "Commands read the project at --root (default: the cwd). Ids accept a unique lowercase hex prefix of at least 8 characters.",
    )
}

/// `cort remind --help`, rendered from `RemindArgs` as the question usage is from
/// `QuestionArgs`.
fn remind_usage_value() -> Value {
    verbs_usage_value(
        RemindArgs::command(),
        "cort remind",
        &format!(
            "Commands read the project at --root (default: the cwd). Ids accept a unique lowercase hex prefix of at least 8 characters. --on is YYYY-MM-DD, YYYY-MM-DD±HH:MM, YYYY-MM-DDTHH:MM or YYYY-MM-DDTHH:MM±HH:MM; without an offset it means this machine's local zone, --lead defaults to 1 for a date and 0 for a time, and add and defer always print the offset used (utc_offset). duplicate needs --of <id>; superseded needs --by <newer id>; done needs --note \"<result>\" and may add --memory <key> to record that note as the result memory superseding <key>'s sole active entry (without --memory the close lists keyword-overlap memory candidates); add --supersedes <id> files the new reminder and closes <id> as superseded by it. Length limits are counted in characters: --text {} characters, --blocks {} characters, --note {} characters. --wake (add) and wake --to take <host>/<window>, letters, digits and . _ - only, at most 128 characters: claudecat's patrol wakes that window when the reminder is due; cort stores it and never checks that the window exists. --dry-run on add, defer, close, edit, wake and note rm runs every check and writes nothing.",
            cort::remind::TEXT_LIMIT_CHARS,
            cort::remind::BLOCKS_LIMIT_CHARS,
            cort::remind::NOTE_LIMIT_CHARS,
        ),
    )
}

/// `cort afk --help`, rendered from `AfkArgs` as the remind usage is from `RemindArgs`.
fn afk_usage_value() -> Value {
    verbs_usage_value(
        AfkArgs::command(),
        "cort afk",
        "`present` only means nobody recorded AFK: the supervisor may have forgotten `cort afk on`, and no agent infers it. AFK is one fleet-wide record in the shared memory database, not per project. `on` and `off` need --quote with the supervisor's own words (at most 280 bytes, never blank, no control characters, refused when it looks like a secret); --note on `on` takes the same text rules; --until takes the cort remind time grammar (YYYY-MM-DD, YYYY-MM-DD±HH:MM, YYYY-MM-DDTHH:MM or YYYY-MM-DDTHH:MM±HH:MM). status -f json answers {\"afk\":bool,\"since\":RFC3339|null,\"until\":RFC3339|null,\"note\":string|null,\"maybe_back_at\":RFC3339|null,\"overdue\":bool}. While AFK, an ordinary prompt only earns a `maybe_back`, but a prompt that is exactly `.` after trimming whitespace is the supervisor's explicit return: hook-remind spawns a detached `cort afk back-dot`, which records a guarded `back` (quote `.`, once per AFK period across machines, nothing when its period is over) and reads back afk=false before reporting success. Set CORT_AFK_DOT_RETURN=0 to opt out; a `.` then counts as an ordinary may-be-back prompt.",
    )
}

/// `cort role --help`, rendered from `RoleArgs` as the remind usage is from `RemindArgs`.
fn role_usage_value() -> Value {
    verbs_usage_value(
        RoleArgs::command(),
        "cort role",
        "Commands read the project at --root (default: the cwd). Role names are [a-z0-9][a-z0-9-]{0,39}; a define replaces the previous card wholesale and undefine removes it (only when no host is assigned and no lease is held); the coordinator lease belongs only to the role named exactly `coordinator` (the exact name is the only way it is recognised); --answers-to takes a role name (same pattern as role names), not a person; --stale-after is minutes and defaults to 30; --priority is an integer, defaults to 100 and lower sorts first. Session identity comes from --session (default `default`), --model and --account (else CORT_ACCOUNT, else the CLAUDE_CONFIG_DIR basename, else `default`). assign (without `--as agent-proposal`), unassign, undefine and releasing another session's lease need the live coordinator lease or --as human. --as also takes agent-proposal on define, claim, assign, unassign, undefine and release: an agent proposal may define a role with no card or claim a role nobody holds; assign with `--as agent-proposal` takes its own path instead (own host only, with the session holding the role's live lease). An agent proposal may never unassign, undefine or release another session's lease.",
    )
}

/// `cort handoff --help`, rendered from `HandoffArgs`.
fn handoff_usage_value() -> Value {
    verbs_usage_value(
        HandoffArgs::command(),
        "cort handoff",
        "Commands read the project at --root (default: the cwd). An item id is <event id>:<n> with the event id as a unique lowercase hex prefix of at least 8 characters, like a1b2c3d4:0.",
    )
}

/// `cort wake --help`, rendered from `WakeArgs` as the remind usage is from `RemindArgs`.
fn wake_usage_value() -> Value {
    verbs_usage_value(
        WakeArgs::command(),
        "cort wake",
        "Bare `cort wake [--session S] [--role R [--claim]] [--source startup|resume|clear|compact] [--root P] [-f json|lean]` prints the wake brief (read-only unless --role and --claim are both passed; --session defaults to CORT_SESSION or `default`). Commands read the project at --root (default: the cwd). A check name is [a-z0-9][a-z0-9-]{0,39}; a probe is a read-only shell command written to the shared memory database by any machine, and runs here only after `cort wake trust` recorded its SHA-256 in the local wake-trust.json; `cort wake trust all-listed` trusts every hash the current checks carry.",
    )
}

fn verbs_usage_value(command: clap::Command, prefix: &str, note: &str) -> Value {
    fn arg_text(arg: &clap::Arg) -> String {
        let id = arg
            .get_value_names()
            .and_then(|names| names.first())
            .map_or_else(|| arg.get_id().as_str().to_uppercase(), ToString::to_string);
        let choices: Vec<String> = arg
            .get_possible_values()
            .iter()
            .map(|v| v.get_name().to_string())
            .collect();
        let value = if choices.is_empty() {
            format!("<{id}>")
        } else {
            format!("<{}>", choices.join("|"))
        };
        let takes_value = !matches!(
            arg.get_action(),
            clap::ArgAction::SetTrue | clap::ArgAction::SetFalse | clap::ArgAction::Count
        );
        let text = match arg.get_long() {
            Some(long) if takes_value => format!("--{long} {value}"),
            Some(long) => format!("--{long}"),
            None => value,
        };
        if matches!(arg.get_action(), clap::ArgAction::Append) {
            format!("{text}...")
        } else {
            text
        }
    }
    fn command_usage(verb: &clap::Command, prefix: &str) -> String {
        let mut parts = vec![format!("{prefix} {}", verb.get_name())];
        // A required one-of group prints as `(--a <A> | --b <B>)` at its first member's
        // position (after `<ID>` on `memory parent`, never before it); its members are
        // not optional.
        let mut required_groups: Vec<(Vec<clap::Id>, String)> = Vec::new();
        // An optional group whose members must come together prints as one optional unit,
        // `[--a <A> --b <B>]`, so the pairing is visible before the parser rejects half of it.
        let mut paired = Vec::new();
        for group in verb.get_groups() {
            if !group.is_required_set() {
                // clap's derive adds an implicit group holding every argument of the struct
                // (named after the struct, not the verb); only an explicitly declared, narrower
                // group describes a pairing. clap 4 `is_multiple` takes `&mut self`, hence the clone.
                let members: Vec<&clap::Id> = group.get_args().collect();
                let implicit = verb
                    .get_arguments()
                    .all(|arg| members.contains(&arg.get_id()));
                if !implicit && group.clone().is_multiple() {
                    let texts: Vec<String> = verb
                        .get_arguments()
                        .filter(|arg| members.contains(&arg.get_id()))
                        .map(arg_text)
                        .collect();
                    paired.push((members, format!("[{}]", texts.join(" "))));
                }
                continue;
            }
            let members: Vec<&clap::Id> = group.get_args().collect();
            let texts: Vec<String> = verb
                .get_arguments()
                .filter(|arg| members.contains(&arg.get_id()))
                .map(arg_text)
                .collect();
            let members: Vec<clap::Id> = members.into_iter().cloned().collect();
            required_groups.push((members, format!("({})", texts.join(" | "))));
        }
        for arg in verb.get_arguments() {
            if let Some((members, text)) = required_groups
                .iter()
                .find(|(m, _)| m.contains(arg.get_id()))
            {
                // Print the group once, at its first member's position.
                if members.first() == Some(arg.get_id()) {
                    parts.push(text.clone());
                }
                continue;
            }
            if let Some((members, text)) = paired.iter().find(|(m, _)| m.contains(&arg.get_id())) {
                // Print the unit once, at its first member's position.
                if members.first() == Some(&arg.get_id()) {
                    parts.push(text.clone());
                }
                continue;
            }
            let text = arg_text(arg);
            let required = arg.is_required_set() && arg.get_default_values().is_empty();
            parts.push(if required { text } else { format!("[{text}]") });
        }
        parts.join(" ")
    }
    let mut commands = serde_json::Map::new();
    for verb in command.get_subcommands() {
        commands.insert(
            verb.get_name().to_string(),
            json!(command_usage(verb, prefix)),
        );
        let sub_prefix = format!("{prefix} {}", verb.get_name());
        for sub in verb.get_subcommands() {
            commands.insert(
                format!("{} {}", verb.get_name(), sub.get_name()),
                json!(command_usage(sub, &sub_prefix)),
            );
        }
    }
    json!({
        "usage": format!("{prefix} <command> [options]"),
        "commands": commands,
        "note": note,
    })
}

/// The arguments cort itself may read as flags. Everything after a bare `--` belongs to another
/// program -- `cort hook-gate set -- /path/gate --help` configures a gate that takes `--help`, it
/// does not ask cort for its usage.
fn before_separator(args: &[String]) -> impl Iterator<Item = &String> {
    args.iter().take_while(|a| *a != "--")
}

/// `--help` and `-h` are flags and count wherever they appear before `--`. The bare word `help` is
/// a command word, so it counts only where one can stand: first, or directly after `memory`,
/// `question`, `remind`, `afk`, `role`, `handoff` or `wake`.
/// Anywhere else it is a value -- `cort memory recall help` searches the ledger for the topic "help".
fn wants_help(args: &[String]) -> bool {
    let at = |i: usize, word: &str| args.get(i).is_some_and(|a| a == word);
    before_separator(args).any(|a| a == "--help" || a == "-h")
        || at(0, "help")
        || ((at(0, "memory")
            || at(0, "question")
            || at(0, "remind")
            || at(0, "afk")
            || at(0, "role")
            || at(0, "handoff")
            || at(0, "wake"))
            && at(1, "help"))
}

/// `cort memory record --help` answers with `record` alone, and `cort memory notes --help` with
/// every `notes` verb: an agent asking about one command should not have to read all of them. The
/// command words are the leading arguments before the first flag; when they name nothing, the
/// whole list is the answer.
fn narrow_usage(mut usage: Value, args: &[String]) -> Value {
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .take_while(|a| !a.starts_with('-') && *a != "help")
        .collect();
    if words.is_empty() {
        return usage;
    }
    let Some(commands) = usage.get("commands").and_then(Value::as_object) else {
        return usage;
    };
    // Longest leading run that names a command: `recall foo --help` is about `recall`.
    let narrowed = (1..=words.len()).rev().find_map(|n| {
        let wanted = words[..n].join(" ");
        let found: serde_json::Map<String, Value> = commands
            .iter()
            .filter(|(key, _)| {
                key.as_str() == wanted
                    || key
                        .strip_prefix(wanted.as_str())
                        .is_some_and(|rest| rest.starts_with(' '))
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        (!found.is_empty()).then_some(found)
    });
    if let Some(narrowed) = narrowed {
        usage["commands"] = Value::Object(narrowed);
    }
    usage
}

/// `--version` is answered by the binary, and that is the whole point of it.
///
/// It used to be intercepted by the installer's shim, which echoed a string baked in at install
/// time and returned *before* the `exec` line -- so it answered identically whether the payload
/// behind it was current, stale, or absent entirely. Everything downstream inherited that:
/// `install.sh --check` compared its own `CORT_VERSION` against a string its own run had written,
/// and the design spec (`docs/superpowers/specs/2026-09-06-cort-upgrade-design.md` §69, §267)
/// recorded the check as one that "can never be inconsistent". Answering from the binary makes the
/// same comparison name the payload that would actually run.
///
/// Plain text, not the JSON every other command emits, and byte-identical to what the shim
/// printed: `--check` greps `head -1` of it, and a JSON first line of `{` is exactly the failure
/// that hid a stale shim on a live machine.
fn wants_version(args: &[String]) -> bool {
    before_separator(args).any(|a| a == "--version" || a == "-V")
}

fn map_index(err: IndexError) -> CortError {
    match err {
        IndexError::Cort(c) => c,
        IndexError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            CortError::new("file_not_found", json!({ "message": io.to_string() }))
        }
        IndexError::Io(io) => {
            CortError::new("file_not_found", json!({ "message": io.to_string() }))
        }
        IndexError::Sqlite(e) => cort::db::classify_sqlite(&e),
        IndexError::FullRebuildRequired { reasons } => {
            CortError::new("full_rebuild_required", json!({ "reasons": reasons }))
        }
    }
}

struct IdxWrap(IndexError);

impl std::fmt::Display for IdxWrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl SqliteErrorCode for IdxWrap {
    fn sqlite_code(&self) -> Option<&str> {
        match &self.0 {
            IndexError::Sqlite(e) => e.sqlite_code(),
            _ => None,
        }
    }
}

struct CortWrap(CortError);

impl std::fmt::Display for CortWrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl SqliteErrorCode for CortWrap {
    fn sqlite_code(&self) -> Option<&str> {
        // `classify_sqlite` folds the raw code into the detail payload precisely so it survives
        // classification; reading it back here is what lets `with_busy_retry` keep retrying a
        // BUSY that crossed a `CortError` boundary. Returning `None` unconditionally made the
        // busy-retry wrappers retry nothing -- the loop only ever saw a codeless error.
        self.0.detail.get("sqlite_code").and_then(Value::as_str)
    }
}

fn unwrap_busy<T, E: SqliteErrorCode + std::fmt::Display>(
    r: Result<T, WithBusyRetryError<E>>,
    map_other: impl FnOnce(E) -> CortError,
) -> Result<T, CortError> {
    match r {
        Ok(v) => Ok(v),
        Err(WithBusyRetryError::Cort(c)) => Err(c),
        Err(WithBusyRetryError::Other(e)) => Err(map_other(e)),
    }
}

fn open_project_tracked(
    root: &Path,
    usage: &mut UsageEvent,
) -> Result<(CanonicalRoot, Db), CortError> {
    match canonicalize_root(root) {
        Ok(canon) => {
            usage.project_id = Some(canon.project_id.clone());
            // `open_db` sets WAL before its own busy timeout, so the pragma itself can meet a
            // concurrent writer and reports BUSY with nothing yet waiting it out. Retried here,
            // raw, because `SqliteErrorCode` is already implemented for `rusqlite::Error`.
            let db = unwrap_busy(
                with_busy_retry(|| open_db(db_path_for(&canon.path_str))),
                |e| cort::db::classify_sqlite(&e),
            )?;
            // The first statement of `ensure_schema` is the first write transaction on the open
            // path, so it is exactly where a refresh hook's concurrent write is met. Foreground
            // commands wait the contention out instead of reporting the store as occupied; the
            // hook path stays as it is -- it opens unmigrated and quiet by contract. Re-running
            // `ensure_schema` after a BUSY is safe: the batch is idempotent and a migration that
            // lost the race rolled back, which is why it starts over rather than resumes.
            unwrap_busy(
                with_busy_retry(|| ensure_schema(&db).map_err(CortWrap)),
                |w| w.0,
            )?;
            Ok((canon, db))
        }
        Err(e) => {
            usage.project_id = Some("_unknown".into());
            Err(map_index(e))
        }
    }
}

/// Open a project without migrating it.
///
/// `open_project_tracked` calls `ensure_schema`, which migrates and sets `graph_pending`
/// (`db.rs:304-323`). That is right for a command a person ran and wrong for a hook: a migration is
/// a table rebuild, the hook has a five-second budget, and its contract is to be silent and exit 0
/// -- so it cannot report a migration it could not finish. It reads the stored version instead and
/// leaves the database as it found it.
fn open_project_unmigrated(
    root: &Path,
    usage: &mut UsageEvent,
) -> Result<(CanonicalRoot, Db), CortError> {
    match canonicalize_root(root) {
        Ok(canon) => {
            usage.project_id = Some(canon.project_id.clone());
            let db =
                open_db(db_path_for(&canon.path_str)).map_err(|e| cort::db::classify_sqlite(&e))?;
            Ok((canon, db))
        }
        Err(e) => {
            usage.project_id = Some("_unknown".into());
            Err(map_index(e))
        }
    }
}

#[derive(Debug, Clone)]
struct UsageEvent {
    command: String,
    project_id: Option<String>,
    args_summary: String,
    read_source: Option<String>,
    requested_content_mode: Option<String>,
    effective_content_mode: Option<String>,
    receipt_hit: Option<bool>,
    index_stale: Option<bool>,
    saved_bytes: i64,
}

struct Emit {
    render_command: Option<&'static str>,
    format: Format,
    payload: Value,
}

fn usage_from_args(args: &[String]) -> UsageEvent {
    let raw = args.first().map(String::as_str).unwrap_or("");
    let known = KNOWN_COMMANDS.contains(&raw);
    let command = if known { raw } else { "unknown" };
    let mut ev = UsageEvent {
        command: command.to_string(),
        project_id: None,
        args_summary: usage::args_summary(None, None, None, None),
        read_source: None,
        requested_content_mode: None,
        effective_content_mode: None,
        receipt_hit: None,
        index_stale: None,
        saved_bytes: 0,
    };
    if !known {
        // An unknown command's only diagnostic value IS the name the caller typed — without
        // it the row is `{"v":1}` and answers nothing about what was mistyped (found mining
        // one quarter's log: 13 such rows). Capped like every other free string in the log.
        let capped = usage::cap_str(raw);
        ev.args_summary = format!(
            "{{\"rejected\":{},\"v\":1}}",
            serde_json::to_string(capped.as_str()).unwrap_or_else(|_| "\"\"".into())
        );
    }
    ev
}

fn fill_stale(usage: &mut UsageEvent, payload: &Value) {
    usage.index_stale = payload.get("index_is_stale").and_then(Value::as_bool);
}

fn finish_record(ev: &UsageEvent, status: &str, error_code: Option<&str>, bytes_out: usize) {
    let rec = CommandRecord {
        now_ms: usage::now_ms(),
        project_id: ev.project_id.clone(),
        command: ev.command.clone(),
        args_summary: ev.args_summary.clone(),
        status: status.to_string(),
        error_code: error_code.map(str::to_string),
        read_source: ev.read_source.clone(),
        requested_content_mode: ev.requested_content_mode.clone(),
        effective_content_mode: ev.effective_content_mode.clone(),
        receipt_hit: ev.receipt_hit,
        index_stale: ev.index_stale,
        bytes_out: bytes_out as i64,
        saved_bytes: ev.saved_bytes,
    };
    usage::record_command(&rec);
}

/// Record the `hook-remind` runs that were killed before they could record themselves, each at the
/// time it started.
fn record_unfinished_reminds() {
    for run in cort::hook_trace::harvest(&cort::hook_trace::dir()) {
        let mut row = hook_row("unfinished", &run.harness, None, None);
        row["phase"] = json!(run.phase);
        row["phase_at_ms"] = json!(run.phase_at_ms);
        row["before_main_ms"] = json!(run.before_main_ms);
        row["io_full_avg10"] = json!(run.io_full_avg10);
        usage::record_command(&CommandRecord {
            now_ms: run.started_ms,
            command: "hook-remind".to_string(),
            args_summary: row.to_string(),
            status: "ok".to_string(),
            ..CommandRecord::default()
        });
    }
}

/// How long after its process was created `hook-remind` stops waiting for its own writes. The
/// harness kills the hook at 5 s and discards an answer already written; on NUC11i5 on 2026-12-22
/// a run was killed in its `usage.db` write with IO full avg10 at 52%, and two others spent 2.8 s
/// and 1.7 s before `main`. The second left over is for the exit itself under that pressure.
#[cfg(target_os = "linux")]
const REMIND_LEAVE_AFTER: Duration = Duration::from_millis(4_000);

/// Run `hook-remind`'s writes after its answer is out (its usage row, the shown-reminder record,
/// earlier runs' `unfinished` rows) in a forked child, and wait for the child only until
/// [`REMIND_LEAVE_AFTER`]: a quick disk finishes inside the wait, so the next prompt sees what this
/// one wrote, and a stalled disk keeps the child, not the hook. The child leads its own session and
/// holds none of the harness's pipes. A process with other threads (a fork would copy their locks
/// mid-use), a failed fork, or another system writes in place, as before.
#[cfg(target_os = "linux")]
fn write_after_remind(started: Instant, work: impl FnOnce()) {
    let threads = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Threads:"))
                .and_then(|n| n.trim().parse::<u32>().ok())
        });
    if threads != Some(1) {
        return work();
    }
    let stay = REMIND_LEAVE_AFTER.saturating_sub(cort::hook_trace::spent(started));
    // SAFETY: the process has this one thread, so the child's copy holds no lock another thread
    // took; it runs only this function's code and leaves by `_exit`, never back into `main`.
    match unsafe { libc::fork() } {
        -1 => work(),
        0 => {
            // SAFETY: plain syscalls on this process's own descriptors and session.
            unsafe {
                libc::setsid();
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if null >= 0 {
                    for fd in 0..3 {
                        libc::dup2(null, fd);
                    }
                    if null > 2 {
                        libc::close(null);
                    }
                }
            }
            #[cfg(debug_assertions)]
            if let Some(ms) = std::env::var("CORT_TEST_REMIND_HOLD_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
            {
                std::thread::sleep(Duration::from_millis(ms));
            }
            work();
            // SAFETY: ends the child without running the parent's exit path a second time.
            unsafe { libc::_exit(0) }
        }
        child => {
            let until = Instant::now() + stay;
            loop {
                let mut status = 0;
                // SAFETY: waits on the child this process just forked, without blocking.
                let done = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
                if done != 0 || Instant::now() >= until {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn write_after_remind(_started: Instant, work: impl FnOnce()) {
    work();
}

/// Write to stdout and flush; whether all of it went out. `print!` panics when the reader is gone
/// (`cort ... | head`), which exits 101 and skips the usage row.
fn write_stdout(text: &str) -> bool {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .is_ok()
}

fn render_emit(emit: &Emit) -> String {
    if emit.render_command == Some("usage") && emit.format == Format::Lean {
        usage::render_usage_lean(&emit.payload)
    } else if emit.render_command == Some("hook-install-all-lean")
        || emit.render_command == Some("internal-shim-lean")
        || emit.render_command == Some("memory-list-lean")
    {
        // Emitted raw. Wrapping these lines in a JSON string would put the installer back where it
        // started -- reaching into a serialised object with a regex -- which is the whole thing
        // `--all --lean` exists to stop.
        emit.payload
            .get("lean")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else if emit.render_command == Some("zonein-lean") {
        // The lean lines are built in `zonein` from the outcome (it knows whether the
        // database was absent, which the JSON payload deliberately does not say).
        emit.payload
            .get("lean")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else if emit.render_command == Some("zoneout-lean") {
        // The lean line is built in `zoneout` from the outcome (it knows whether the
        // database was absent, which the JSON payload deliberately does not say).
        emit.payload
            .get("lean")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else if (emit.render_command == Some("afk-lean")
        || emit.render_command == Some("afk-back-dot"))
        && emit.format == Format::Lean
    {
        emit.payload
            .get("lean")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else if emit.render_command == Some("memory-keys-lean") {
        cort::memory_store::render_keys_lean(&emit.payload)
    } else if emit.render_command == Some("memory-recall-lean") {
        cort::memory_store::render_recall_lean(&emit.payload)
    } else if matches!(
        emit.render_command,
        Some("hook-recall" | "hook-remind" | "hook-wake" | "hook-snap" | "hook-continue")
    ) {
        emit.payload.as_str().unwrap_or_default().to_string()
    } else if let Some(verb) = emit
        .render_command
        .and_then(|c| c.strip_prefix("question-"))
        .filter(|_| emit.format == Format::Lean)
    {
        cort::question_store::render_lean(verb, &emit.payload)
    } else if let Some(verb) = emit
        .render_command
        .and_then(|c| c.strip_prefix("remind-"))
        .filter(|_| emit.format == Format::Lean)
    {
        cort::remind_store::render_lean(verb, &emit.payload)
    } else if let Some(verb) = emit
        .render_command
        .and_then(|c| c.strip_prefix("role-"))
        .filter(|_| emit.format == Format::Lean)
    {
        cort::role_store::render_lean(verb, &emit.payload)
    } else if let Some(verb) = emit
        .render_command
        .and_then(|c| c.strip_prefix("handoff-"))
        .filter(|_| emit.format == Format::Lean)
    {
        cort::handoff_store::render_lean(verb, &emit.payload)
    } else if let Some(verb) = emit
        .render_command
        .and_then(|c| c.strip_prefix("wake-"))
        .filter(|_| emit.format == Format::Lean)
    {
        cort::wake_check_store::render_lean(verb, &emit.payload)
    } else if emit.render_command == Some("hook-gate") && emit.format == Format::Lean {
        let p = &emit.payload;
        let field = |key: &str| match p.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        };
        let mut lines = vec![
            format!("state\t{}", field("state")),
            format!("path\t{}", field("path")),
        ];
        for key in [
            "command",
            "timeout_ms",
            "reason",
            "executable_exists",
            "executable",
        ] {
            lines.push(format!("{key}\t{}", field(key)));
        }
        format!("{}\n", lines.join("\n"))
    } else {
        render(emit.render_command, emit.format, &emit.payload)
    }
}

fn resolve_fmt(raw: Option<&str>) -> Result<Format, CortError> {
    parse_format(raw)
        .ok_or_else(|| CortError::new("unknown_format", json!({ "hint": "--format json|lean" })))
}

fn parse_i64_flag(raw: Option<&str>, default: i64) -> i64 {
    raw.and_then(|s| s.parse::<f64>().ok())
        .map(|n| n as i64)
        .unwrap_or(default)
}

/// `--also` takes words: a blank value would be a second query that selects everything.
fn also_query(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        Err(
            "--also needs a query: give the same words in the other language, or drop --also"
                .into(),
        )
    } else {
        Ok(raw.to_string())
    }
}

/// The subcommand path `args` reached inside `command`, and the node that path names: positional
/// values and flags never name a subcommand, so the walk stops at the first token that is not
/// one and the path is never polluted by an id or a date ("remind close", never
/// "remind close 9681143d").
fn subcommand_walk<'a>(
    path: &str,
    args: &[String],
    command: &'a clap::Command,
) -> (String, &'a clap::Command) {
    let mut node = command;
    let mut reached = path.to_string();
    for token in before_separator(args) {
        let Some(sub) = node.find_subcommand(token.as_str()) else {
            break;
        };
        reached.push(' ');
        reached.push_str(token);
        node = sub;
    }
    (reached, node)
}

/// The argument a clap context string names: its first word (`--reason <REASON>` is `--reason`),
/// with the angle brackets of a group spelling (`<--a <A>|--b <B>>`) taken off first so the
/// answer still starts with a flag.
fn clap_arg_name(raw: &str) -> &str {
    let stripped = raw
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw);
    stripped.split_whitespace().next().unwrap_or(stripped)
}

/// Drop ANSI styling from a clap-rendered fragment. Kept defensively: clap colours its
/// rendered errors when its stderr is a TTY (ColorChoice::Auto), and neither detail JSON nor a
/// lean stderr line may carry escape codes. The tests run on pipes and never exercise this, so
/// without the strip a stray `ESC[` would first appear in a line an agent pipes somewhere
/// else.
fn plain_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        // `ESC [ ... m`: skip the sequence; anything else malformed keeps the byte, it is
        // content.
        if chars.next() != Some('[') {
            out.push(c);
            continue;
        }
        for c in chars.by_ref() {
            if c.is_ascii_alphabetic() {
                break;
            }
        }
    }
    out
}

/// clap's message with the usage dump dropped but the `tip:` lines kept: everything from the
/// diagnosis up to the `Usage:` line, minus blanks and the `For more information` trailer. The
/// usage block carries the whole option list -- exactly what buried the real error in issue #12
/// -- while a `tip: a similar argument exists: '--reason'` line is part of the diagnosis itself,
/// so it stays (round 2).
fn clap_message(err: &clap::Error) -> String {
    let rendered = plain_ansi(&err.to_string());
    let kept: Vec<&str> = rendered
        .lines()
        .take_while(|line| !line.starts_with("Usage:"))
        .filter(|line| !line.trim().is_empty() && !line.starts_with("For more information"))
        .collect();
    if kept.is_empty() {
        rendered.trim_end().to_string()
    } else {
        kept.join("\n")
    }
}

/// A clap parse failure of the command named `path` ("remind"), mapped to cort's error
/// vocabulary. `args` are the words clap was parsing (the slice after the command word) and
/// `command` the same group's `Command`; together they name the subcommand path the caller
/// actually reached, so `detail.command` is `"remind close"`, never null.
///
/// An unrecognized subcommand keeps `unknown_command` and answers with the valid continuations
/// of the path reached (the top level answers from `dispatch` with `KNOWN_COMMANDS`); so does
/// clap's help-on-missing-subcommand, which is the same question ("which verbs exist") and was
/// answered the same way before. Every other failure -- a bad value, an unknown flag, a missing
/// or conflicting argument -- is `invalid_argument` naming the argument clap refused. Before
/// this split every one of them reported `unknown_command` with the whole top-level command
/// list, and an agent piping `--format lean` output read the failure as success (issue #12).
/// `--help`/`--version` never arrive here: `main` intercepts them first, and the arg structs
/// carry no such flag.
fn clap_fail(path: &str, args: &[String], command: &clap::Command, err: clap::Error) -> CortError {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let (reached, node) = subcommand_walk(path, args, command);
    let context_string = |kind: ContextKind| -> Option<String> {
        match err.get(kind) {
            Some(ContextValue::String(one)) => Some(one.clone()),
            _ => None,
        }
    };
    // clap's did-you-mean, when it has one: the argument it thinks was mistyped
    // (`--reson` → `--reason`), else the value, else the first suggested subcommand. It rides
    // in detail as `suggest` and the lean error line ends with `(did you mean '--reason'?)`.
    let suggest = context_string(ContextKind::SuggestedArg)
        .or_else(|| context_string(ContextKind::SuggestedValue))
        .or_else(|| match err.get(ContextKind::SuggestedSubcommand) {
            Some(ContextValue::Strings(list)) => list.first().cloned(),
            _ => None,
        });
    match err.kind() {
        ErrorKind::InvalidSubcommand
        | ErrorKind::DisplayHelp
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        | ErrorKind::DisplayVersion => {
            let typed = context_string(ContextKind::InvalidSubcommand);
            let command =
                typed.map_or_else(|| reached.clone(), |typed| format!("{reached} {typed}"));
            let known: Vec<String> = node
                .get_subcommands()
                .map(|sub| sub.get_name().to_string())
                .collect();
            // clap's help-shaped errors keep their whole rendered text as the message: it is
            // the usage the caller asked for by omitting the verb, not a dump hiding a
            // diagnosis.
            let message = if err.kind() == ErrorKind::InvalidSubcommand {
                clap_message(&err)
            } else {
                plain_ansi(&err.to_string())
            };
            let mut detail = json!({
                "command": command,
                "known": known,
                "message": message,
            });
            if let Some(suggest) = suggest {
                detail["suggest"] = json!(suggest);
            }
            CortError::new("unknown_command", detail)
        }
        _ => {
            let argument = match err.get(ContextKind::InvalidArg) {
                Some(ContextValue::String(one)) => Some(clap_arg_name(one).to_string()),
                Some(ContextValue::Strings(list)) => {
                    let names: Vec<String> =
                        list.iter().map(|s| clap_arg_name(s).to_string()).collect();
                    (!names.is_empty()).then(|| names.join(", "))
                }
                _ => None,
            };
            // A conflict built with `Command::error` (the `--of`/`--by` pairing refusal) carries
            // no InvalidArg context; its message opens with the flag it refuses, so that word is
            // the argument. Genuine clap conflicts carry the context and never reach this.
            let argument = argument.or_else(|| {
                (err.kind() == ErrorKind::ArgumentConflict)
                    .then(|| {
                        plain_ansi(&err.to_string())
                            .split_whitespace()
                            .find(|word| word.starts_with("--"))
                            .map(|word| {
                                word.chars()
                                    .take_while(|c| {
                                        c.is_ascii_alphanumeric() || *c == '-' || *c == '_'
                                    })
                                    .collect::<String>()
                            })
                            .filter(|word| word.len() > 2)
                    })
                    .flatten()
            });
            let expected = match err.get(ContextKind::ValidValue) {
                Some(ContextValue::Strings(list)) => json!(list),
                _ => Value::Null,
            };
            let value = context_string(ContextKind::InvalidValue);
            let mut detail = json!({
                "command": reached,
                "message": clap_message(&err),
            });
            if let Some(argument) = argument {
                detail["argument"] = json!(argument);
            }
            if !expected.is_null() {
                detail["expected"] = expected;
            }
            if let Some(value) = value {
                detail["value"] = json!(value);
            }
            if let Some(suggest) = suggest {
                detail["suggest"] = json!(suggest);
            }
            // Issue #14: a bad `cort remind close --reason` is almost always free text
            // that belongs in --note; say so on the refusal itself (the lean line
            // carries the hint too, see render::error_line).
            if reached == "remind close"
                && detail["argument"] == json!("--reason")
                && detail.get("value").is_some()
            {
                detail["hint"] = json!("free text goes in --note");
            }
            CortError::new("invalid_argument", detail)
        }
    }
}

/// The extra-direction half of the `--of`/`--by` pairing rule. The missing direction is
/// declared on the arguments themselves (`required_if_eq("reason", "duplicate")` on `--of`,
/// `required_if_eq("reason", "superseded")` on `--by`), so clap refuses it as its own
/// MissingRequiredArgument naming the flag. The other direction -- `--of` beside a reason that
/// is not duplicate, `--by` beside one that is not superseded -- has no declarative form in
/// clap 4: conflicts are unconditional argument-id pairs, and there is no conflicts-if-equal.
/// So the refusal is built with clap's own `Command::error(ArgumentConflict, …)` and mapped by
/// `clap_fail` exactly like a parse refusal, coming back `invalid_argument` naming the flag
/// rather than as a hand-built error shape. The store re-checks both directions for library
/// callers.
fn pairing_fail(args: &[String], flag: &str, allowed: &str) -> CortError {
    let mut cmd = RemindArgs::command();
    let err = cmd.error(
        clap::error::ErrorKind::ArgumentConflict,
        format!("{flag} is only for --reason {allowed}"),
    );
    clap_fail("remind", args, &cmd, err)
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct IndexArgs {
    root: Option<PathBuf>,
    #[arg(long)]
    incremental: bool,
    /// Spawned by the self-heal path (`heal.rs`), never typed by a person: take the project's
    /// heal lock first so two stale queries cannot rebuild twice, and mark the usage row so
    /// the census can say a background heal happened. Exits quietly when the lock is busy.
    #[arg(long = "heal-background")]
    heal_background: bool,
    #[arg(short = 'f', long = "format")]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct RootArgs {
    root: Option<PathBuf>,
    #[arg(short = 'f', long = "format")]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HookSuggestArgs {
    /// Which harness wired this hook. Recorded on the usage row so the adoption mining can tell
    /// one harness's fires from another's -- they all call this one binary and write to one
    /// database, and a row that cannot say where it came from cannot be compared against any single
    /// harness's transcripts. Supplied by the installer, which is the only thing that knows; never
    /// sniffed from the environment, because a guess here silently corrupts the measurement.
    #[arg(long = "harness")]
    harness: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HookInstallArgs {
    /// The settings.json to edit. Defaults to $CLAUDE_SKILL_HOME (or ~/.claude)/settings.json --
    /// the same override the installer uses to place the skill.
    #[arg(long = "settings")]
    settings: Option<String>,
    /// The command line to configure. Defaults to this binary's own path plus `hook-suggest`.
    #[arg(long = "command")]
    command: Option<String>,
    /// Take the entry back out instead of putting one in.
    #[arg(long = "remove")]
    remove: bool,
    /// Which of the two hooks to act on: `pre` (the thin trigger on the matched tool) or `post`
    /// (the index refresh). Defaults to `pre`, so every existing caller keeps its meaning.
    /// `--remove` ignores it and takes both out, because uninstalling is one act.
    #[arg(long = "event")]
    event: Option<String>,
    /// Which settings dialect the target file speaks: `json` (Claude Code, and Grok through it),
    /// `codex` (nested `[[hooks.PreToolUse]]` groups), `kimi` (a flat `[[hooks]]` array). Defaults
    /// to the target's extension -- `.toml` means Codex, anything else JSON -- which held while
    /// `.toml` named exactly one harness. It no longer does: Kimi's file is also called
    /// `config.toml`, so that harness must say so, and sniffing the path for `.kimi-code` would put
    /// the answer back in the hands of a string nobody controls (`KIMI_CODE_HOME` can point
    /// anywhere).
    #[arg(long = "format")]
    format: Option<String>,
    /// Report what is wired without writing anything -- what `install.sh --check` needs.
    #[arg(long = "status")]
    status: bool,
    /// Act on every harness and both events in one call, resolving each file and each command from
    /// the table in this binary rather than from the caller. Ignores `--settings`, `--format`,
    /// `--event` and `--command`: naming any of them would be the caller restating what `--all`
    /// exists to own.
    #[arg(long = "all")]
    all: bool,
    /// With `--all`: the cort the harness should run. Required, never defaulted to this binary --
    /// the installed layout puts a shim in front of the real executable and the wired command has
    /// to name the shim.
    #[arg(long = "command-prefix")]
    command_prefix: Option<String>,
    /// With `--all`: one tab-separated line per entry instead of JSON, so `install.sh` reads the
    /// result with `read` rather than with a second JSON parser written in `sed`.
    #[arg(long = "lean")]
    lean: bool,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct FormatOnlyArgs {
    #[arg(short = 'f', long = "format")]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct ProjectsArgs {
    #[arg(short = 'f', long = "format")]
    format: Option<String>,
    /// One lean line for a caller that wants the compatibility answer and not the population.
    #[arg(long)]
    verdict: bool,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct InternalShimArgs {
    #[arg(long = "cort-home")]
    cort_home: String,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct ImpactArgs {
    #[arg(long)]
    symbol: Option<String>,
    #[arg(long)]
    depth: Option<String>,
    #[arg(short = 'f', long = "format")]
    format: Option<String>,
    /// Report what the enumeration may have missed, not just what it found: `dependents=0` and "no
    /// caller was ever extracted" look identical without this.
    #[arg(long)]
    coverage: bool,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct UsageArgs {
    #[arg(allow_hyphen_values = true)]
    days: Option<String>,
    #[arg(short = 'f', long = "format")]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct MemoryArgs {
    #[command(subcommand)]
    action: MemoryAction,
}

/// The output choice of the `memory` verbs that have a lean form: `-f json|lean`, as every other
/// command group spells it, or the older `--lean`.
#[derive(clap::Args, Debug)]
#[group(skip)]
struct LeanArg {
    #[arg(short = 'f', long = "format", value_parser = ["json", "lean"], conflicts_with = "lean")]
    format: Option<String>,
    #[arg(long)]
    lean: bool,
}

impl LeanArg {
    fn on(&self) -> bool {
        self.lean || self.format.as_deref() == Some("lean")
    }
}

#[derive(Subcommand, Debug)]
enum MemoryAction {
    /// Link, list, or unlink the project id a renamed repository had before (its old origin).
    Alias {
        #[command(subcommand)]
        action: AliasAction,
    },
    /// Opt in, inspect, and upload Claude Code harness notes.
    Notes {
        #[command(subcommand)]
        action: NotesAction,
    },
    Configure {
        #[arg(long)]
        url: String,
        #[arg(long, required = true)]
        token_stdin: bool,
    },
    ImportConfig {
        #[arg(long)]
        from: PathBuf,
    },
    /// `--source` and `--line` anchor the claim together: the `anchor` group is usage-only (the pairing
    /// itself is enforced by `requires`) so `--help` prints them as one optional unit.
    #[command(group(clap::ArgGroup::new("anchor").args(["source", "line"]).multiple(true)))]
    Record {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        key: String,
        #[arg(long)]
        claim: String,
        /// Expected-result date `YYYY-MM-DD` (#29): while this entry stays active past
        /// that date, recall and the wake brief mark it `[waiting since <date>]`.
        #[arg(long = "waiting-until", value_name = "YYYY-MM-DD")]
        waiting_until: Option<String>,
        #[arg(long, requires = "line")]
        source: Option<PathBuf>,
        #[arg(long, requires = "source")]
        line: Option<usize>,
        #[arg(long, conflicts_with = "replace")]
        supersedes: Vec<String>,
        #[arg(long)]
        replace: bool,
        /// Tag the new entry (2b): repeatable `<name>=<value>` (name 1-32 bytes, value
        /// 1-64 bytes; names stored lowercased). Needs the bound namespace's lifecycle
        /// switched on — validated, with the switch, before the entry is written; the tag
        /// events land only after the entry does. `resolve` has no `--tag` (§3.1).
        #[arg(long = "tag", value_name = "NAME=VALUE")]
        tag: Vec<String>,
        /// `project` (default: this project's ledger) or `global` (the global-lessons
        /// namespace every project reads); an unknown value is refused before any read.
        /// A global claim should carry the lesson shape: `Lesson: <what happened>.
        /// Evidence: <concrete number, file or observation>. Why it recurred: <the cause
        /// that let it happen twice>. Rule: <the transferable imperative>.`
        #[arg(long, default_value = "project", value_parser = ["project", "global"])]
        scope: String,
        /// Lean prints one line: the verb, the new id's first 8 characters, the key.
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Lift an active project entry to a global lesson: a copy under the global namespace
    /// with its origin stamped, the origin entry untouched.
    Globalize {
        /// Full id or unique lowercase-hex prefix (at least 8 characters).
        id: String,
        /// Reshaped claim for the global copy; without it the origin claim is copied
        /// verbatim, and the origin entry keeps its own claim either way.
        #[arg(long, value_name = "TEXT")]
        claim: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Lean prints `globalized <new-id8> from <origin-id8>`.
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Alias for record with repeated --supersedes.
    ///
    /// `--source` and `--line` anchor the claim together: the `anchor` group is usage-only (the pairing
    /// itself is enforced by `requires`) so `--help` prints them as one optional unit.
    #[command(group(clap::ArgGroup::new("anchor").args(["source", "line"]).multiple(true)))]
    Resolve {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        key: String,
        #[arg(long)]
        claim: String,
        #[arg(long, requires = "line")]
        source: Option<PathBuf>,
        #[arg(long, requires = "source")]
        line: Option<usize>,
        #[arg(long, required = true)]
        supersedes: Vec<String>,
        /// `project` (default: this project's ledger) or `global` (the global-lessons
        /// namespace); resolution adjudicates inside the named scope only.
        #[arg(long, default_value = "project", value_parser = ["project", "global"])]
        scope: String,
        /// Lean prints one line: the verb, the new id's first 8 characters, the key.
        #[command(flatten)]
        lean: LeanArg,
    },
    Recall {
        query: String,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value = "unknown", value_parser = HARNESS_VALUES)]
        harness: String,
        #[arg(long)]
        json: bool,
        /// Also show entries the lifecycle hides (archived, dropped or wrong), each labelled.
        #[arg(long)]
        all: bool,
        /// One more query in the same read (repeatable), e.g. the same words in the other
        /// language; the answer lists each query's own hits under `queries`.
        #[arg(long, value_parser = also_query)]
        also: Vec<String>,
        /// Filter hits by tag (2b): repeatable `name` (entry carries the name) or
        /// `name=value` (exact value), AND-ed over the query and every `--also`, in layer 1
        /// and layer 2 alike. Names are lowercased before matching; `machine=`/`source=`
        /// match the entry's recorded machine / cited source file (derived tags, §4.2).
        #[arg(long = "tag", value_name = "NAME[=VALUE]")]
        tag: Vec<String>,
        /// Layer 1: search the keys alone; one compact row per hit, no claims.
        #[arg(long)]
        keys: bool,
        /// One tab-separated line per hit, claims whole; with --keys the five key fields.
        #[command(flatten)]
        lean: LeanArg,
    },
    Status {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Read-only listing of the active entries with the tier each would get (issue #11 phase 0);
    /// on a lifecycle-enabled project each non-hidden entry also carries a display-only score
    /// (`score_basis=unmeasured`); writes nothing.
    List {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Tiers epoch as a local date; default: today.
        #[arg(long, value_name = "YYYY-MM-DD")]
        epoch: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    Check {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    /// Short-term entry to long-term (needs `lifecycle on`); --parent also declares its
    /// parent after the promotion lands (a failed parent write is the named partial
    /// commit `memory_parent_not_recorded`).
    Promote {
        id: String,
        /// The declared parent's full id or unique prefix; checked before any write.
        #[arg(long = "parent", value_name = "ID")]
        parent_target: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Hide an entry from recall; an entry that mentions the user needs --superseded-by or --quote.
    Archive {
        id: String,
        #[arg(long = "superseded-by", value_name = "ID", conflicts_with = "quote")]
        superseded_by: Option<String>,
        #[arg(long, value_name = "TEXT")]
        quote: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Discard a short-term entry; same release rule as archive.
    Drop {
        id: String,
        #[arg(long = "superseded-by", value_name = "ID", conflicts_with = "quote")]
        superseded_by: Option<String>,
        #[arg(long, value_name = "TEXT")]
        quote: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Bring an archived, dropped or wrong entry back.
    Restore {
        id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Prune an entry that was never true from every recall surface at once; evidence is
    /// mandatory: --quote (at most 600 bytes) or --superseded-by, not both, not neither.
    MarkWrong {
        id: String,
        #[arg(long = "superseded-by", value_name = "ID")]
        superseded_by: Option<String>,
        #[arg(long, value_name = "TEXT")]
        quote: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Record that this entry was cited/applied in real work (2c §2.2's cited channel):
    /// writes today's `use` row under the entry's own project; a same-day repeat answers
    /// `already: true` and writes nothing new.
    Use {
        id: String,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Set an entry's declared parent, or clear it with --none (2b; needs `lifecycle on`
    /// and a visible entry; the target must be long_term or forgetting_candidate).
    #[command(group(clap::ArgGroup::new("parent_target").args(["parent_id", "none"]).required(true).multiple(false)))]
    Parent {
        id: String,
        /// The declared parent's full id or unique lowercase-hex prefix (at least 8 characters).
        #[arg(value_name = "PARENT-ID", conflicts_with = "none")]
        parent_id: Option<String>,
        /// Clear the declared parent.
        #[arg(long = "none")]
        none: bool,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Set or remove an entry's tags (2b): positional <name>=<value> sets and
    /// --remove <name> removals may appear together; one event per name that changes.
    Tag {
        id: String,
        /// One or more <name>=<value> to set (name 1-32 bytes, value 1-64 bytes).
        #[arg(value_name = "NAME=VALUE")]
        sets: Vec<String>,
        /// One or more tag names to remove.
        #[arg(long = "remove", value_name = "NAME", num_args = 1..)]
        removes: Vec<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Switch the lifecycle (tiers, hiding) on or off for this project (or the bound namespace).
    Lifecycle {
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Bind the stored project id verbatim (never re-digested); default: this project.
        #[arg(long, value_name = "STORED-ID")]
        project: Option<String>,
        /// Bind the global namespace; sugar for --project <GLOBAL_PROJECT>. Not with --project.
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
    /// Entries due for review across the whole system (every enabled component plus the global
    /// namespace, each entry once), oldest due first, each with the commands that settle it;
    /// --all adds hidden entries, superseded entries' events and orphan events. Read-only.
    /// --scope global lists the global namespace alone. Scores shown are display-only
    /// (`score_basis=unmeasured`); no threshold is enforced.
    Review {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        all: bool,
        /// List only the global namespace's dues (#20 §6.3's symmetric filter).
        #[arg(long, value_name = "global", value_parser = ["global"])]
        scope: Option<String>,
        #[command(flatten)]
        lean: LeanArg,
    },
}

/// The harnesses `--harness` may name, on `memory recall` and on the `question` verbs.
const HARNESS_VALUES: [&str; 6] = ["unknown", "claude-code", "codex", "kimi", "grok", "other"];

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct QuestionArgs {
    #[command(subcommand)]
    action: QuestionAction,
}

#[derive(Subcommand, Debug)]
enum QuestionAction {
    /// Ask the human a question; refused as `exists` when it was already asked.
    Add {
        #[arg(long)]
        text: String,
        /// `K=text`, repeatable.
        #[arg(long = "option", value_name = "K=TEXT")]
        option: Vec<String>,
        #[arg(long)]
        recommend: Option<String>,
        #[arg(long)]
        blocks: Option<String>,
        #[arg(long)]
        by: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Open questions by default; `<id>` shows one with its events, `--match` searches all.
    List {
        id: Option<String>,
        #[arg(long, conflicts_with_all = ["answered", "closed", "all"])]
        open: bool,
        #[arg(long, conflicts_with_all = ["closed", "all"])]
        answered: bool,
        #[arg(long, conflicts_with = "all")]
        closed: bool,
        #[arg(long)]
        all: bool,
        #[arg(long = "match", num_args = 1.., action = clap::ArgAction::Append)]
        terms: Vec<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Record the human's answer; `--quote` is their words, byte for byte.
    Answer {
        id: String,
        #[arg(long)]
        answer: String,
        #[arg(long)]
        quote: Option<String>,
        /// The offered option's key.
        #[arg(long)]
        option: Option<String>,
        /// Bare: replace the one current answer; with ids: name every current answer.
        #[arg(long, num_args = 0..)]
        replace: Option<Vec<String>>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Close a question as stale, moot, or a duplicate of another.
    Close {
        id: String,
        #[arg(long, value_parser = ["stale", "moot", "duplicate"])]
        reason: String,
        #[arg(long)]
        of: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct AfkArgs {
    #[command(subcommand)]
    action: AfkAction,
}

#[derive(Subcommand, Debug)]
enum AfkAction {
    /// Record that the supervisor is away, in their own words.
    On {
        /// The supervisor's own words; at most 280 bytes.
        #[arg(long)]
        quote: Option<String>,
        /// `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM` (this machine's local zone), each also with `±HH:MM`.
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Record that the supervisor is back, in their own words.
    Off {
        /// The supervisor's own words; at most 280 bytes.
        #[arg(long)]
        quote: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Written by the prompt hook, not a verb to type: record that the supervisor may be back
    /// (the prompt's hash, never its text), once per AFK period. Never records `back`.
    MaybeBack {
        #[arg(long)]
        session: String,
        /// The prompt's sha256, 64 hex characters.
        #[arg(long = "prompt-sha256")]
        prompt_sha256: String,
        /// The away id the hook's snapshot saw: the record lands only while that away is
        /// still the newest state event, else nothing is written (`period_over`).
        #[arg(long = "away-id")]
        away_id: String,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, short = 'f')]
        format: Option<String>,
    },
    /// Written by the prompt hook, not a verb to type: record the guarded `back` for the
    /// supervisor's explicit `.` return (quote `.`, the prompt's hash never its text), once
    /// per AFK period. Lands only while its away is still the newest state event, else
    /// nothing is written (`period_over`).
    BackDot {
        #[arg(long)]
        session: String,
        /// The prompt's sha256, 64 hex characters.
        #[arg(long = "prompt-sha256")]
        prompt_sha256: String,
        /// The away id the hook's snapshot saw: the record lands only while that away is
        /// still the newest state event, else nothing is written (`period_over`).
        #[arg(long = "away-id")]
        away_id: String,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, short = 'f')]
        format: Option<String>,
    },
    /// The folded presence state. `present` only means nobody recorded AFK.
    Status {
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct RemindArgs {
    #[command(subcommand)]
    action: RemindAction,
}

#[derive(Subcommand, Debug)]
enum RemindAction {
    /// File a dated task; it surfaces from the day before its date, or from its time of day.
    Add {
        #[arg(long)]
        text: String,
        /// `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM` (this machine's local zone), each also with `±HH:MM`.
        #[arg(long)]
        on: String,
        /// Days early it surfaces, 0-30; 1 for a date and 0 for a time when omitted.
        #[arg(long)]
        lead: Option<u32>,
        #[arg(long)]
        blocks: Option<String>,
        #[arg(long)]
        force: bool,
        /// File this reminder and close that one as superseded by it, in one write.
        #[arg(long, value_name = "ID")]
        supersedes: Option<String>,
        /// The window to wake when it is due, `<host>/<window>`; see `wake`.
        #[arg(long, value_name = "HOST/WINDOW")]
        wake: Option<String>,
        /// Run every check (including the similar/exists read) and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Not closed by default, soonest first; `<id>` shows one with its events, `--match` searches all.
    List {
        id: Option<String>,
        #[arg(long, conflicts_with_all = ["closed", "all"])]
        open: bool,
        #[arg(long, conflicts_with = "all")]
        closed: bool,
        #[arg(long)]
        all: bool,
        #[arg(long = "match", num_args = 1.., action = clap::ArgAction::Append)]
        terms: Vec<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Show one reminder with its event history; an alias of `list <id>` (the usage
    /// row's verb is `show`).
    Show {
        id: String,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Move the effective date to a new `--on`; refused on a closed reminder. The lead stays, unless
    /// a date becomes a time of day or the other way round.
    Defer {
        id: String,
        /// `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM` (this machine's local zone), each also with `±HH:MM`.
        #[arg(long)]
        on: String,
        #[arg(long)]
        note: Option<String>,
        /// Run every check and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Close as done (needs --note \"<result>\"; --memory <key> also records it as that key's result memory), moot, a duplicate of another reminder, or superseded by a newer one.
    Close {
        id: String,
        #[arg(long, value_parser = ["done", "moot", "duplicate", "superseded"])]
        reason: String,
        /// The kept reminder, when the reason is duplicate.
        #[arg(long, value_name = "ID", required_if_eq("reason", "duplicate"))]
        of: Option<String>,
        /// The newer reminder's id.
        #[arg(long, value_name = "ID", required_if_eq("reason", "superseded"))]
        by: Option<String>,
        /// The result, in one sentence. Required for `--reason done` (#29); optional
        /// for moot, duplicate and superseded.
        #[arg(long)]
        note: Option<String>,
        /// Resolve the memory under this key with the note as its result (#29, done
        /// only): the note is recorded as a new entry superseding that key's sole
        /// active entry.
        #[arg(long = "memory", value_name = "KEY")]
        memory: Option<String>,
        /// Run every check and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Correct the reminder's text; the previous text stays in the event history.
    /// Refused on a closed reminder.
    Edit {
        id: String,
        /// The new text, at most 600 characters.
        #[arg(long)]
        text: String,
        /// Why the text changed; becomes the reminder's latest note.
        #[arg(long)]
        note: Option<String>,
        /// Run every check and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Set or remove the window claudecat's patrol wakes when the reminder is due. Refused on a
    /// closed reminder.
    #[command(group = clap::ArgGroup::new("target").required(true).args(["to", "none"]))]
    Wake {
        id: String,
        /// `<host>/<window>`, as claudecat registers it, e.g. `NUC11i5/persona`.
        #[arg(long, value_name = "HOST/WINDOW")]
        to: Option<String>,
        /// Wake no window.
        #[arg(long)]
        none: bool,
        /// Run every check and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Retract one of a reminder's notes by its number as `list <id>` shows it.
    Note {
        #[command(subcommand)]
        action: NoteAction,
    },
}

#[derive(clap::Subcommand, Debug)]
enum NoteAction {
    /// Retract note `<n>` (1-based, as `list <id>` numbers it) of a reminder.
    Rm {
        id: String,
        n: u32,
        /// Run every check and write nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct RoleArgs {
    #[command(subcommand)]
    action: RoleAction,
}

#[derive(Subcommand, Debug)]
enum RoleAction {
    /// Define (or replace wholesale) a role's card; a field not given is absent, not inherited.
    /// The coordinator role is recognised only by the exact name `coordinator`; a name that merely
    /// contains it defines an ordinary role (the output carries a `hint`).
    Define {
        role: String,
        #[arg(long)]
        duties: Option<String>,
        #[arg(long)]
        keeps: Option<String>,
        #[arg(long)]
        may: Option<String>,
        #[arg(long = "must-not")]
        must_not: Option<String>,
        /// A role name (same pattern as role names, e.g. `coordinator`), not a person.
        #[arg(long = "answers-to")]
        answers_to: Option<String>,
        #[arg(long = "if-coordinator-absent")]
        if_coordinator_absent: Option<String>,
        /// Marks a role that may take over the coordinator lease when it is stale.
        #[arg(long)]
        deputy: bool,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long = "host-kind")]
        host_kind: Option<String>,
        /// Minutes a lease stays live without a claim or renew; 30 when omitted.
        #[arg(long = "stale-after")]
        stale_after: Option<u32>,
        /// Placement priority; lower resolves first. 100 when omitted.
        #[arg(long)]
        priority: Option<u32>,
        #[arg(long)]
        quote: Option<String>,
        /// Who is acting: `human` (recorded, not verified) or `agent-proposal` (#19 §2: allowed
        /// only when the role is not yet defined; recorded on the event).
        #[arg(long = "as", value_parser = ["human", "agent-proposal"])]
        as_human: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// The cast list, or one role's card.
    Show {
        role: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Record where a role should live; needs the live coordinator lease or --as human.
    /// `--as agent-proposal` takes its own path instead: own host only, with the session
    /// holding the role's live lease.
    Assign {
        role: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "as", value_parser = ["human", "agent-proposal"])]
        as_human: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Remove a host's placement of a role; needs the live coordinator lease or --as human.
    Unassign {
        role: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "as", value_parser = ["human", "agent-proposal"])]
        as_human: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Remove a role's card; needs the live coordinator lease or --as human. Refused
    /// (`role_undefine_blocked`, listing every blocker) while a host is assigned or a lease is held.
    Undefine {
        role: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "as", value_parser = ["human", "agent-proposal"])]
        as_human: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Take a role's lease; refused (`role_held`) while another session holds it live, a
    /// takeover when the previous lease is stale. `--as agent-proposal` refuses any unreleased
    /// lease of another session (#19 §2: a takeover still needs a human).
    Claim {
        role: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        account: Option<String>,
        /// Who is acting: `human` (recorded, not verified) or `agent-proposal`.
        #[arg(long = "as", value_parser = ["human", "agent-proposal"])]
        as_human: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Release a lease (--holder for another session's, which needs the coordinator lease or
    /// --as human).
    Release {
        role: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        holder: Option<String>,
        #[arg(long)]
        why: Option<String>,
        #[arg(long = "as", value_parser = ["human", "agent-proposal"])]
        as_human: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Renew every lease this session holds live; no-op otherwise. --background prints nothing
    /// and exits 0 on every path (a hook kicks it).
    Renew {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        background: bool,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Every standing lease: role, session, host, model, harness, account, claimed, last seen,
    /// expiry, live|stale, drift. `-f json` (the default) is the machine-readable contract.
    Who {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct SnapArgs {
    /// Defaults to the role this session holds (live or stale); `(none)` when it holds none (#41).
    #[arg(long)]
    role: Option<String>,
    /// Defaults to `CORT_SESSION` when set.
    #[arg(long)]
    session: Option<String>,
    /// Repeats; `--probe` and `--until`, when given, need exactly one entry per `--item` (an
    /// empty entry gives that item nothing). No `--item` carries the previous snap's items
    /// forward.
    #[arg(long = "item")]
    item: Vec<String>,
    #[arg(long = "probe")]
    probe: Vec<String>,
    /// A date (`YYYY-MM-DD`, the item expires after that local day) or short free text.
    #[arg(long = "until")]
    until: Vec<String>,
    #[arg(long, value_parser = HARNESS_VALUES)]
    harness: Option<String>,
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct ZoneoutArgs {
    /// Defaults to `CORT_SESSION` when set.
    #[arg(long)]
    session: Option<String>,
    /// What this session is doing now (one text, at most 280 bytes).
    #[arg(long)]
    doing: Option<String>,
    /// This session's next step (one text, at most 280 bytes).
    #[arg(long)]
    next: Option<String>,
    /// What this session promised; repeats.
    #[arg(long = "promised")]
    promised: Vec<String>,
    /// Whom this session is waiting for; repeats.
    #[arg(long = "waiting")]
    waiting: Vec<String>,
    /// Remove the note instead of writing one; refused together with any field.
    #[arg(long)]
    clear: bool,
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct ZoneinArgs {
    /// Defaults to `CORT_SESSION` when set.
    #[arg(long)]
    session: Option<String>,
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct SleepArgs {
    /// Defaults to the role this session holds (live or stale); `(none)` when the session holds none (#41).
    #[arg(long)]
    role: Option<String>,
    /// Defaults to `CORT_SESSION` when set.
    #[arg(long)]
    session: Option<String>,
    /// Repeats; `--status` needs exactly one entry per `--item`, and `--probe`, `--until` and
    /// `--why`, when given, one entry each too (an empty entry gives that item nothing).
    #[arg(long = "item")]
    item: Vec<String>,
    #[arg(long = "status", value_parser = ["done", "handed_over", "abandoned", "unhandled"])]
    status: Vec<String>,
    #[arg(long = "probe")]
    probe: Vec<String>,
    /// A date (`YYYY-MM-DD`, the item expires after that local day) or short free text.
    #[arg(long = "until")]
    until: Vec<String>,
    #[arg(long = "why")]
    why: Vec<String>,
    #[arg(long, value_parser = HARNESS_VALUES)]
    harness: Option<String>,
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
    format: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HandoffArgs {
    #[command(subcommand)]
    action: HandoffAction,
}

#[derive(Subcommand, Debug)]
enum HandoffAction {
    /// Open items of the roles' sessions, oldest first; `--role` picks one, `--all` shows the
    /// closed ones too.
    List {
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Take an open item over for this session. `<item-id>` is `<event id prefix>:<n>`.
    Adopt {
        item_id: String,
        #[arg(long)]
        session: String,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Close an open item without taking it.
    Drop {
        item_id: String,
        #[arg(long)]
        why: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct WakeArgs {
    #[command(subcommand)]
    action: Option<WakeAction>,
    #[arg(long)]
    session: Option<String>,
    #[arg(long)]
    role: Option<String>,
    /// Claim `--role` instead of reading only; ignored unless `--role` is also given.
    #[arg(long)]
    claim: bool,
    #[arg(long, value_parser = ["startup", "resume", "clear", "compact"])]
    source: Option<String>,
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
    format: Option<String>,
}

#[derive(Subcommand, Debug)]
enum WakeAction {
    /// Startup checks: add, remove, list.
    Check {
        #[command(subcommand)]
        action: WakeCheckAction,
    },
    /// Trust a listed probe's SHA-256 locally (`all-listed` trusts every listed hash).
    Trust {
        /// A probe hash prefix of at least 8 hex characters, or `all-listed`.
        #[arg(value_name = "PROBE-SHA8|ALL-LISTED")]
        probe: String,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Run the trusted checks now and print the results.
    RunChecks {
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum WakeCheckAction {
    /// File a startup check; the probe runs at wake only once trusted on this machine.
    Add {
        /// `[a-z0-9][a-z0-9-]{0,39}`.
        name: String,
        #[arg(long)]
        probe: String,
        /// A regex the probe's stdout must match (besides exiting 0) for the check to be ok.
        #[arg(long)]
        expect: Option<String>,
        /// Text shown when the check is not ok.
        #[arg(long = "if-missing")]
        if_missing: Option<String>,
        /// Only checks carrying this role run/list when the filter is given.
        #[arg(long)]
        role: Option<String>,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// Remove a check by name.
    Remove {
        name: String,
        #[arg(long, value_parser = HARNESS_VALUES)]
        harness: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
    /// The active checks, each with its probe's sha8 and trusted|untrusted on this machine.
    List {
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(short = 'f', long = "format", value_parser = ["json", "lean"])]
        format: Option<String>,
    },
}

#[derive(clap::Args, Debug)]
#[command(group(clap::ArgGroup::new("from").required(true).multiple(false).args(["from_remote", "from_project"])))]
struct AliasWriteArgs {
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[arg(long)]
    from_remote: Option<String>,
    #[arg(long)]
    from_project: Option<String>,
}

impl AliasWriteArgs {
    fn from(&self) -> cort::memory_store::AliasFrom {
        match &self.from_remote {
            Some(remote) => cort::memory_store::AliasFrom::Remote(remote.clone()),
            None => cort::memory_store::AliasFrom::Project(
                self.from_project.clone().unwrap_or_default(),
            ),
        }
    }
}

#[derive(Subcommand, Debug)]
enum AliasAction {
    Add(AliasWriteArgs),
    List {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    Remove(AliasWriteArgs),
}

#[derive(Subcommand, Debug)]
enum NotesAction {
    OptIn {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    OptOut {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    Status,
    Upload {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        verbose: bool,
        #[arg(long, hide = true)]
        background: bool,
    },
    List {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    Show {
        note_id: String,
    },
}

fn pin_bin() -> Result<String, CortError> {
    let bin = resolve_ast_grep_bin()?;
    assert_ast_grep_version(&bin)?;
    Ok(bin)
}

fn gate_arg_error(message: &str) -> CortError {
    CortError::new("gate_invalid_args", json!({ "message": message }))
}

fn gate_status(format: Format) -> Emit {
    let path = gate::path();
    let payload = match gate::load() {
        GateConfig::Unconfigured => json!({
            "state": "unconfigured", "path": path, "command": null,
            "timeout_ms": null, "reason": null,
            "executable_exists": null, "executable": null,
        }),
        GateConfig::Invalid { reason } => json!({
            "state": "invalid", "path": path, "command": null,
            "timeout_ms": null, "reason": reason,
            "executable_exists": null, "executable": null,
        }),
        GateConfig::Configured {
            command,
            timeout_ms,
        } => {
            let executable = Path::new(&command[0]);
            let metadata = std::fs::metadata(executable).ok();
            let executable_exists = metadata.is_some();
            #[cfg(unix)]
            let can_execute = {
                use std::os::unix::fs::PermissionsExt;
                metadata
                    .as_ref()
                    .is_some_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            };
            #[cfg(not(unix))]
            let can_execute = metadata.as_ref().is_some_and(|m| m.is_file());
            json!({
                "state": "configured", "path": path, "command": command,
                "timeout_ms": timeout_ms, "reason": null,
                "executable_exists": executable_exists, "executable": can_execute,
            })
        }
    };
    Emit {
        render_command: Some("hook-gate"),
        format,
        payload,
    }
}

fn cmd_hook_gate(args: &[String]) -> Result<Emit, CortError> {
    match args.first().map(String::as_str) {
        Some("set") => {
            let separator = args
                .iter()
                .position(|s| s == "--")
                .ok_or_else(|| gate_arg_error("set requires -- before the command"))?;
            let options = &args[1..separator];
            let mut timeout_ms = None;
            let mut index = 0;
            while index < options.len() {
                if options[index] != "--timeout-ms" || timeout_ms.is_some() {
                    return Err(gate_arg_error("unknown or repeated set option"));
                }
                let value = options
                    .get(index + 1)
                    .ok_or_else(|| gate_arg_error("--timeout-ms requires a value"))?;
                timeout_ms = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| gate_arg_error("--timeout-ms must be an unsigned integer"))?,
                );
                index += 2;
            }
            let command = args[separator + 1..].to_vec();
            let path = gate::save(command, timeout_ms)?;
            Ok(Emit {
                render_command: None,
                format: Format::Json,
                payload: json!({ "path": path, "state": "configured" }),
            })
        }
        Some("clear") if args.len() == 1 => {
            let removed = gate::clear().map_err(|e| {
                CortError::new(
                    "gate_storage_error",
                    json!({ "path": gate::path(), "message": e.to_string() }),
                )
            })?;
            Ok(Emit {
                render_command: None,
                format: Format::Json,
                payload: json!({ "path": gate::path(), "removed": removed }),
            })
        }
        Some("status") => {
            let format = match &args[1..] {
                [] => Format::Json,
                [flag, value] if flag == "-f" || flag == "--format" => resolve_fmt(Some(value))?,
                _ => return Err(gate_arg_error("status accepts only -f json|lean")),
            };
            Ok(gate_status(format))
        }
        _ => Err(gate_arg_error("expected set, clear, or status")),
    }
}

fn dispatch(args: &[String], usage: &mut UsageEvent, started: Instant) -> Result<Emit, CortError> {
    let command = args.first().map(String::as_str);
    match command {
        Some("index") => cmd_index(&args[1..], usage),
        Some("status") => cmd_status(&args[1..], usage),
        Some("projects") => cmd_projects(&args[1..], usage),
        Some("delete") => cmd_delete(&args[1..], usage),
        Some("impact") => cmd_impact(&args[1..], usage),
        Some("usage") => cmd_usage(&args[1..], usage),
        Some("memory") => cmd_memory(&args[1..], usage),
        Some("question") => cmd_question(&args[1..], usage),
        Some("remind") => cmd_remind(&args[1..], usage),
        Some("afk") => cmd_afk(&args[1..], usage),
        Some("role") => cmd_role(&args[1..], usage),
        Some("snap") => cmd_snap(&args[1..], usage),
        Some("zoneout") => cmd_zoneout(&args[1..], usage),
        Some("zonein") => cmd_zonein(&args[1..], usage),
        Some("sleep") => cmd_sleep(&args[1..], usage),
        Some("handoff") => cmd_handoff(&args[1..], usage),
        Some("wake") => cmd_wake(&args[1..], usage),
        Some("measure") => cmd_measure(&args[1..], usage),
        Some("hook-suggest") => cmd_hook_suggest(&args[1..], usage),
        Some("hook-refresh") => cmd_hook_refresh(&args[1..], usage),
        Some("hook-recall") => cmd_hook_recall(&args[1..], usage, started),
        Some("hook-remind") => cmd_hook_remind(&args[1..], usage, started),
        Some("hook-wake") => cmd_hook_wake(&args[1..], usage, started),
        Some("hook-snap") => cmd_hook_snap(&args[1..], usage, started),
        Some("hook-sleep") => cmd_hook_sleep(&args[1..], usage, started),
        Some("hook-continue") => cmd_hook_continue(&args[1..], usage),
        Some("hook-gate") => cmd_hook_gate(&args[1..]),
        Some("hook-install") => cmd_hook_install(&args[1..], usage),
        Some("internal-shim") => cmd_internal_shim(&args[1..], usage),
        Some("internal-ast-grep") => cmd_internal_ast_grep(usage),
        Some("internal-manifest-keys") => cmd_internal_manifest_keys(usage),
        other => Err(CortError::new(
            "unknown_command",
            json!({
                "command": other,
                "known": KNOWN_COMMANDS,
            }),
        )),
    }
}

/// `{"hook":"<outcome>","v":1}` -- the same JSON-object shape every other command's
/// `args_summary` carries, so one parser reads the whole column.
/// `v: 2` adds `harness`. A v1 row predates the field and is not attributable to any harness --
/// `unspecified`, never defaulted to the one that happened to be wired first.
///
/// `declared` is recorded only when it disagrees with `harness`, because a disagreement is the
/// finding: one settings file can be read by more than one harness, and the flag then names the
/// installer's intent rather than the process that actually ran.
///
/// `v: 3` adds `model`, and the harness field alone is why it had to. A router -- this machine runs
/// one, `kimicode` -> `~/.claude-code-router/.../cc_claude` -- launches real Claude Code against a
/// different model's endpoint. Same binary, same `settings.json`, same `~/.claude/projects`, so
/// `harness_of` correctly answers `claude-code` and there is nothing left to tell the rows apart:
/// on 2026-09-03 the local Claude Code corpus held ~2,167 assistant messages from
/// `muse-spark-1.2-contributor`, `stealth/ox-alpha`, four `glm-5.*` variants, `deepseek-v4-flash`,
/// `k3` and `qwen3.5:4b` against ~5,072 Anthropic ones -- about 30% of a corpus quoted as evidence
/// about how *the agent* behaves. Harness is which program ran; model is who answered, and every
/// behavioural claim (search-without-cort rates, multi-hop error rates, uptake) is a claim about
/// the second one. The payload has carried it all along (`model`, beside `transcript_path` and
/// `session_id`; `docs/2026-09-02-hook-wiring-correction.md` §12) and nothing read it.
///
/// Omitted rather than guessed when the payload has none, and a v1/v2 row is a row from before the
/// field existed -- the version tells a reader which of the two silences it is looking at.
///
/// `v: 4` added the per-search keys stamped beside the outcome where the probe produced them:
/// `symbol` on `hit`/`hit_stale`/`no_index`/`no_index_hinted`/`no_evidence`, and `why` (an
/// identifier from the removed judging hook's `NoEvidenceWhy` vocabulary) on `no_evidence`.
/// A symbol name is a program identifier, not payload content -- the same class of fact as the
/// `decline` tag and the shape fingerprint.
///
/// `v: 5` added `demand` only when the hook emitted a suggestion: a redacted, 240-character
/// excerpt of the latest user-authored prompt, or a status explaining why none was captured.
/// Those two keys belong to a v≤5 row; the suggestion itself was removed in `v: 6`.
///
/// `v: 6` is the thin trigger. `hook-suggest` now writes only `no_payload` (stdin was not a
/// payload this hook could read) and `fired` (it was), and a `fired` row carries `tool`, the
/// harness's own tool name when that name is an identifier and `unrecognised` otherwise. The
/// `symbol`, `why`, `decline`, `shape`, `demand` and `kind` keys appear only in v≤5 rows, which
/// stay in `usage.db` for the 90-day retention (and forever on the remote). `hook-refresh` shares
/// this row shape, so its rows are v6 too and unchanged in every field they carry.
///
/// Still within `v: 6`, `hook-recall` rows may add network timings (additive keys, so no bump):
/// `stall` on `remote_timeout`, `remote_unreachable` and the watchdog's own `watchdog` row (the
/// phase reached -- `dns`, `connect`, `tls`, `response`, or `budget` when the call gave up before
/// sending -- with per-phase `*_ms`), and `net` on a successful read. A row without them either
/// predates them or made no request.
fn hook_row(outcome: &str, harness: &str, declared: Option<&str>, model: Option<&str>) -> Value {
    let mut v = json!({ "v": 6, "hook": outcome, "harness": harness });
    if let Some(d) = declared {
        v["harness_declared"] = json!(d);
    }
    if let Some(m) = model.filter(|m| !m.is_empty()) {
        v["model"] = json!(m);
    }
    v
}

fn hook_args(outcome: &str, harness: &str, declared: Option<&str>, model: Option<&str>) -> String {
    hook_row(outcome, harness, declared, model).to_string()
}

/// 在已序列化的 hook row 上補一個穩定識別子。值永遠是識別子而非 payload 內容，兩個呼叫端共用
/// 同一份解析與退場行為，免得其中一個悄悄漂走。
fn hook_args_tag(hook_args_json: &str, key: &str, value: &str) -> String {
    let mut v: Value =
        serde_json::from_str(hook_args_json).unwrap_or_else(|_| json!({ "hook": "unknown" }));
    v[key] = json!(value);
    v.to_string()
}

/// The `tool` a fire row carries: the harness's own `tool_name` when it is shaped like an
/// identifier, `unrecognised` otherwise.
///
/// This is an identifier, not content, and it is the only payload value besides `model` and
/// `transcript_path` that the row reads. The check is hand-written rather than a regex because the
/// crate carries no regex and this is the whole rule: 1-64 bytes of `[A-Za-z0-9_.:-]`. Names that
/// are outside it -- a Kimi/MCP spelling with spaces, a number, a missing field, anything longer --
/// all collapse to one value, so the mining asks "how often was this harness's tool name outside
/// the vocabulary" rather than reading arbitrary payload text back out of a log.
fn hook_tool_label(v: &Value) -> &str {
    match v.get("tool_name").and_then(Value::as_str) {
        Some(name)
            if !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')) =>
        {
            name
        }
        _ => "unrecognised",
    }
}

fn model_of_payload(v: &Value) -> Option<&str> {
    v.get("model").and_then(Value::as_str)
}

/// Which harness is running this hook, taken from what the harness said about itself.
///
/// The installer's `--harness` flag is an intent, and on 2026-09-02 that intent was measured wrong:
/// Grok reads `~/.claude/settings.json` for Claude Code compatibility, so the entry `install.sh`
/// wired there fires inside Grok too and carries `--harness claude-code` with it. Every one of those
/// rows would have been counted as a Claude Code injection with no Claude transcript to match.
///
/// `transcript_path` settles it without guessing: it is the harness naming its own session file,
/// not an environment variable that happens to be set. When it names a harness we know, that wins
/// over the flag and the flag is recorded alongside so the disagreement stays visible. When it
/// names nothing we recognise, the flag stands -- a declared value is still better than none.
///
/// Kimi (`kimi-code`) is deliberately absent from the list below, for a narrower reason than the
/// first version of this comment gave. Its `PreToolUse` payload does carry identity -- the runner
/// prepends `hook_event_name`, `session_id`, `cwd` and `client_type` to the tool fields
/// (`tool_name`, `tool_input`, `tool_call_id`), observed byte-for-byte on a live run, 2026-09-02 --
/// but no transcript path under either spelling, and neither spelling occurs anywhere in the
/// shipped `@moonshot-ai/kimi-code` bundle. A `/.kimi-code/` arm sat here until that was checked:
/// it could never match, and an arm that cannot fire made this list look like it covered a harness
/// that is not wired at all. The earlier claim that the payload carried the tool fields "and
/// nothing else" was read off `runPreToolUse` alone and missed what the runner adds; the conclusion
/// survived the correction, the reasoning did not. Re-add the arm when a Kimi payload actually
/// carries a path -- not on the assumption that it does.
///
/// Whether to wire Kimi at all was once a separate decision, not a leftover. Its `PreToolUse` keeps
/// only results whose `action` is `block` and discards every allow-shaped one before the model sees
/// it (`blockDecision`; every other hook event drops its result outright), so while `hook-suggest`
/// delivered a suggestion an entry there would have had to trade that rule for a deny
/// (`docs/2026-09-02-hook-wiring-correction.md` §14). The thin trigger has nothing to deliver: it
/// writes a row and returns `{}`, so the block-shaped-only rule costs it nothing, and Kimi is
/// wired like the other two. Its rows are the ones `harness_of` cannot settle from the payload --
/// no transcript path -- and they carry the declared `kimi-code`, which is the honest answer.
fn harness_of(payload: &Value, declared: &str) -> (String, Option<String>) {
    let path = payload
        .get("transcript_path")
        .or_else(|| payload.get("transcriptPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let observed = if path.contains("/.grok/") {
        Some("grok")
    } else if path.contains("/.codex/") {
        Some("codex")
    } else if path.contains("/.claude/") {
        Some("claude-code")
    } else {
        None
    };
    match observed {
        Some(o) if o != declared => (o.to_string(), Some(declared.to_string())),
        Some(o) => (o.to_string(), None),
        None => (declared.to_string(), None),
    }
}

/// A `PostToolUse` hook on the edit tools, not a verb anyone types. It brings this project's index
/// up to the tree it now describes and records private-memory save classification. It always
/// outputs `{}`; the private-memory nudge was removed on 2026-12-07.
///
/// Why it exists. The `PreToolUse` hook could already tell that the index was behind, and all it
/// could do was say so -- and measured, saying so is worth almost nothing: 19 `cort index` runs
/// against 2,700+ hook fires in 90 days on this machine, and in the one live run where a model read
/// the warning it re-ran its grep instead. Worse, the staleness that hook reported compared git
/// heads, so the window in which a file is edited and not yet committed -- most of the time anyone
/// is working -- reads as fresh while the answers are already wrong. That window is where the
/// 2026-09-02 `impact` run put a caller at line 467 that was really at 482.
///
/// Three rules, and each one is a refusal:
///
/// * **It never creates an index.** No row in `projects` means this tree was never indexed on
///   purpose, and a hook that starts indexing whatever directory an agent edited in would be a
///   side effect nobody asked for. Bootstrapping stays an explicit `cort index`.
/// * **It gives up rather than wait.** Another refresh, or a real `cort index`, may hold the write
///   lock; a busy database is a reason to do nothing, not to block the agent's next tool call.
///   Nothing is lost -- the next edit refreshes it.
/// * **It always succeeds.** Exit 0, and it prints `{}`. (Until 2026-12-07 a qualifying
///   private-memory save also got one capture line; see `notes_kick::capture`.) A
///   `PostToolUse` hook that reports failure would put an error in front of the user for a cache
///   they did not ask about, on a tool call that already succeeded.
///
/// The cost was measured before it was built: 23-37ms when nothing changed (the common case, since
/// most edits touch one file that is already current by the time a second tool call lands), ~206ms
/// after one edited file. `incremental_index` does its work in transactions, so the harness killing
/// this at its timeout rolls back rather than leaving a half-written graph.
fn cmd_hook_refresh(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    // Same `--harness` the installer already passes on this entry's command line (`install.sh`
    // builds both events' commands from one template), and the same row shape `hook-suggest`
    // writes (`hook_row`, now `v: 6`). It was being discarded: the argument list arrived as
    // `_args` and the summary was a bare `outcome=`, so once three harnesses were wired every
    // reindex became an anonymous row and "is Kimi's post-hook actually firing?" had no answer
    // in the data. That is the defect
    // `f3cb567f` fixed for the pre-event and never carried across to this one.
    let declared = HookSuggestArgs::try_parse_from(args.iter())
        .ok()
        .and_then(|a| a.harness)
        .unwrap_or_else(|| "unspecified".to_string());
    // The payload is read for two fields only. Which file changed is `incremental_index`'s
    // question, not ours -- but `transcript_path` is the harness naming its own session file and it
    // outranks the flag for the reason `harness_of` documents (Grok runs the entry installed as
    // `claude-code`), and `model` is the only thing that separates a router's session from the
    // harness it is wearing.
    let mut payload = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut payload);
    let parsed = serde_json::from_str::<Value>(&payload).ok();
    let (harness, declared_differs) = match parsed.as_ref() {
        Some(v) => harness_of(v, &declared),
        None => (declared, None),
    };
    let model = parsed
        .as_ref()
        .and_then(model_of_payload)
        .map(str::to_string);
    let edited = parsed
        .as_ref()
        .and_then(|v| v.get("tool_input"))
        .and_then(|i| i.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let stated_cwd = parsed
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let edited_for_notes = edited.as_ref().map(|p| {
        if p.is_relative() {
            stated_cwd.clone().unwrap_or_else(cwd).join(p)
        } else {
            p.clone()
        }
    });
    let notes = cort::notes_kick::kick(edited_for_notes.as_deref());
    let capture = cort::notes_kick::capture(
        &cort::notes_kick::NotesKickPaths::current(),
        &harness,
        edited_for_notes.as_deref(),
    );
    let output = || Emit {
        payload: json!({}),
        format: Format::Lean,
        render_command: Some("hook-refresh"),
    };
    // Every return from here on knows its harness, so every one kicks collection; `kick`
    // does its own upgrade check, which is why the stand-down below kicks too.
    let quiet = |outcome: &str, usage: &mut UsageEvent| {
        let row = hook_args_tag(
            &hook_args(
                outcome,
                &harness,
                declared_differs.as_deref(),
                model.as_deref(),
            ),
            "collect",
            cort::collect::kick(&harness),
        );
        let row = hook_args_tag(&row, "notes", notes);
        usage.args_summary = hook_args_tag(&row, "capture", capture);
        Ok(output())
    };

    // Upgrade stand-down (spec §3b). An upgrade holding admission exclusive is publishing a
    // new generation; refreshing an index against the old pack mid-flip would stamp it with a
    // dead extractor identity. The contract already says give up rather than wait, and an
    // upgrade in flight is exactly "rather than wait" — so: record the cause (unattributable
    // silences cannot be tuned, same rule as the decline tags) and go quiet. This branch sits
    // before any pack read or database open; only the payload was read, for attribution.
    let _guard = match cort::upgrade::try_protected_entry(&cache_dir()) {
        Ok(g) => g,
        Err(_) => return quiet("upgrade_stood_down", usage),
    };

    // Which project to repair comes from the edited file, not from the shell's working directory.
    // The comment above says which *file* changed is `incremental_index`'s question -- true, and
    // only once the right project is open. An agent that runs `cd rust && cargo test` used to take
    // every later edit's repair with it: measured at 79 `no_index` rows in four hours of editing
    // this repository, while the index drifted two lines behind and `status` still said fresh.
    //
    // `tool_input.file_path` is what Claude Code's Write and Edit send, absolute, captured rather
    // than assumed (`docs/2026-09-05-posttooluse-payloads.md`). `Bash` sends no path, and Codex,
    // Kimi, MultiEdit and NotebookEdit were never captured -- all of those fall through to the
    // payload's own `cwd`, which the harness asserts, and then to the process's, which it merely
    // inherited.
    // A path decides on its own. Falling back to cwd when an explicit path owns no index would
    // refresh a project that was never edited.
    //
    // A *relative* path still needs a base, and the base is the payload's `cwd` before the
    // process's, for the same reason the no-path arm below prefers it: one the harness asserts, one
    // it merely inherited. Claude Code sends absolute paths, so this arm is unexercised there --
    // but the two uncaptured harnesses are exactly where a relative path would arrive, and
    // resolving it against a directory the harness never claimed would repair the wrong project
    // with every test still green.
    let base = || stated_cwd.clone().unwrap_or_else(cwd);
    let resolved = match edited {
        Some(p) if p.is_relative() => project_root_for_path(&base().join(p)),
        Some(p) => project_root_for_path(&p),
        None => project_root_for_path(&base()),
    };
    let root = match resolved {
        Ok(Some(root)) => root,
        Ok(None) => return quiet("no_index", usage),
        // A candidate database exists and would not answer. Guessing an outer project instead
        // would repair the wrong index; the outcome for "could not do the work" already exists.
        Err(_) => return quiet("db_unavailable", usage),
    };
    // The same helpers `cmd_index` uses, deliberately: opening the database by anything other than
    // `db_path_for` silently addresses a different file, which is exactly how the first version of
    // this function reported success while refreshing nothing.
    let Ok(bin) = pin_bin() else {
        return quiet("no_ast_grep", usage);
    };
    let Ok((canon, mut db)) = open_project_unmigrated(&root, usage) else {
        return quiet("db_unavailable", usage);
    };
    match incremental_index(&mut db, &bin, &canon.path, RebuildPolicy::Forbid) {
        Ok(r) if r.files_reindexed > 0 || r.files_removed > 0 => {
            // The counts stay, but inside the object rather than beside it: this row used to be a
            // bare `outcome=refreshed reindexed=N removed=M`, which is not the JSON shape
            // `hook_args` documents for the whole column, so one parser could not read it.
            let mut row = hook_row(
                "refreshed",
                &harness,
                declared_differs.as_deref(),
                model.as_deref(),
            );
            row["reindexed"] = json!(r.files_reindexed);
            row["removed"] = json!(r.files_removed);
            let row = hook_args_tag(&row.to_string(), "collect", cort::collect::kick(&harness));
            let row = hook_args_tag(&row, "notes", notes);
            usage.args_summary = hook_args_tag(&row, "capture", capture);
            Ok(output())
        }
        Ok(_) => quiet("already_current", usage),
        Err(cort::indexer::IndexError::FullRebuildRequired { reasons }) => {
            let mut row = hook_row(
                "rebuild_required",
                &harness,
                declared_differs.as_deref(),
                model.as_deref(),
            );
            row["reasons"] = json!(reasons);
            let row = hook_args_tag(&row.to_string(), "collect", cort::collect::kick(&harness));
            let row = hook_args_tag(&row, "notes", notes);
            usage.args_summary = hook_args_tag(&row, "capture", capture);
            Ok(output())
        }
        Err(_) => quiet("busy_or_failed", usage),
    }
}

/// A `PreToolUse` hook, not a verb anyone types. It records one row per fire and kicks the
/// collection lanes. Its own judgment stays silent; a configured external gate's exit 75
/// is the only path that sends a deny to the agent.
///
/// This is what is left of the suggestion. The announcement was measured worthless -- 409 searches
/// in skill-bearing sessions followed by zero `cort` calls, then 0/9 external uptake and a window
/// in which no suggestion anyone acted on fired -- so the product removed it rather than keep
/// tuning it. What remains is the demand instrument: a fire is a fact about how often an agent
/// reaches for a matched tool (every `Bash` call, plus Kimi's `Grep`), and the row says which
/// harness and model ran, which project it ran in, and which tool was about to run.
/// `CORT_SUGGEST` no longer exists; nothing here reads it.
///
/// The row is decided before anything can fail: `no_payload` is installed first, and only a
/// payload that was actually read replaces it with `fired`. A payload the harness never finished
/// sending is not a fire, so that arm does not kick collection either.
fn cmd_hook_suggest(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let declared = HookSuggestArgs::try_parse_from(args.iter())
        .ok()
        .and_then(|a| a.harness)
        .unwrap_or_else(|| "unspecified".to_string());
    usage.args_summary = hook_args("no_payload", &declared, None, None);
    let mut payload = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut payload);
    let quiet = || {
        Ok(Emit {
            payload: json!({}),
            format: Format::Lean,
            render_command: Some("hook-suggest"),
        })
    };
    let Ok(v) = serde_json::from_str::<Value>(&payload) else {
        return quiet();
    };
    // A payload with no `tool_input` (absent or null) is one this hook could not read -- the
    // harness has not said what it is about to run. It stays `no_payload` and does not kick: there
    // is no fire to collect.
    if matches!(v.get("tool_input"), None | Some(Value::Null)) {
        return quiet();
    }
    let (harness, declared_differs) = harness_of(&v, &declared);
    let model = model_of_payload(&v);
    // The project is the directory the hook ran in, canonicalised and hashed -- the same id
    // `cort index` will take for it, so a fire row joins the projects table without a second
    // derivation. No git and no database: the old probe opened the project's index and read its
    // head to decide whether to suggest, and none of that decision is left to make. Not
    // `canonicalize_root`: it `expect`s a UTF-8 path, and a hook must never panic, so a directory
    // that is not UTF-8 simply has no project on its row.
    usage.project_id = std::fs::canonicalize(cwd())
        .ok()
        .and_then(|path| path.to_str().map(project_id_for));
    let row = hook_args_tag(
        &hook_args("fired", &harness, declared_differs.as_deref(), model),
        "tool",
        hook_tool_label(&v),
    );
    // Only a fired Bash call reaches the optional external gate.
    let hand_off = if v.get("tool_name").and_then(Value::as_str) == Some("Bash") {
        cort::gate::hand_off(&cort::gate::load(), payload.as_bytes())
    } else {
        cort::gate::HandOff {
            tag: "not_shell",
            elapsed_ms: None,
            deny_reason: None,
        }
    };
    let mut row = hook_args_tag(&row, "gate", hand_off.tag);
    if let Some(ms) = hand_off.elapsed_ms {
        row = hook_args_tag(&row, "gate_ms", &ms.to_string());
    }
    let row = hook_args_tag(&row, "collect", cort::collect::kick(&harness));
    let row = hook_args_tag(&row, "notes", cort::notes_kick::kick(None));
    // A fire that names its session also keeps that session's role lease alive: at most one
    // detached `cort role renew` per session per 5 minutes, never waited on (docs/memory.md).
    let renew = v
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|id| {
            let root = v
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(cwd);
            cort::wake::renew_kick(id, &root, model)
        });
    usage.args_summary = match renew {
        Some(tag) => hook_args_tag(&row, "renew", tag),
        None => row,
    };
    if let Some(reason) = hand_off.deny_reason {
        Ok(Emit {
            payload: json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }}),
            format: Format::Lean,
            render_command: Some("hook-suggest"),
        })
    } else {
        quiet()
    }
}

/// `SessionStart`: claim or renew this session's role lease and print the wake brief.
///
/// The usage row names the outcome, the resolution kind and the lease step, plus the harness and
/// model every hook row carries -- never role text, session ids or card text. It is its own row
/// schema (`v: 1`), not `hook_row`'s `v: 6`. Every outcome is `Ok` with exit 0: a session start
/// must never be blocked, and the watchdog in `main` ends a run that outlasts its budget.
fn cmd_hook_wake(
    args: &[String],
    usage: &mut UsageEvent,
    started: Instant,
) -> Result<Emit, CortError> {
    let declared = HookSuggestArgs::try_parse_from(args.iter())
        .ok()
        .and_then(|a| a.harness)
        .unwrap_or_else(|| "unspecified".to_string());
    let mut input = String::new();
    let parsed = std::io::stdin()
        .read_to_string(&mut input)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&input).ok());
    let (harness, differs) = parsed
        .as_ref()
        .map(|v| harness_of(v, &declared))
        .unwrap_or((declared, None));
    let model = parsed.as_ref().and_then(model_of_payload);
    // Published before anything can stall, so the watchdog's row names the harness and model.
    let mut watchdog_row = hook_row("watchdog", &harness, differs.as_deref(), model);
    watchdog_row["v"] = json!(1);
    let _ = WAKE_WATCHDOG_ROW.set(watchdog_row);
    let text_of = |key: &str| {
        parsed
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let session_id = text_of("session_id");
    let transcript_path = text_of("transcript_path");
    let source = cort::wake::Source::parse(text_of("source").as_deref());
    let root = text_of("cwd").map(PathBuf::from).unwrap_or_else(cwd);
    usage.project_id = std::fs::canonicalize(&root)
        .ok()
        .and_then(|p| p.to_str().map(project_id_for));
    if let Some(project) = &usage.project_id {
        let _ = WAKE_WATCHDOG_PROJECT.set(project.clone());
    }
    // The environment is read once here, at the edge: a dispatched run (sdk- entrypoint or
    // CORT_WAKE_CLAIM=0) neither shows nor spends the coordinator ask line.
    let headless = cort::afk_local::is_headless(
        std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
        std::env::var("CORT_WAKE_CLAIM").ok().as_deref(),
    );
    let mut result = if parsed.is_none() {
        cort::wake::unavailable("failed")
    } else {
        // #19 §13.5: `wake::run` needs the harness, because the accept line is printed only for
        // claude-code (Codex has no SessionEnd hook, so a role it took could never be released).
        cort::wake::run(
            &root,
            session_id.as_deref(),
            source,
            model,
            &harness,
            started,
            transcript_path.as_deref(),
            headless,
        )
    };
    // Spent by `main` once stdout took the brief: a watchdog win parks this path before it.
    set_shown_ask(result.ask.take());
    let mut row = hook_row(result.outcome, &harness, differs.as_deref(), model);
    row["v"] = json!(1);
    if let Some(fields) = cort::wake::row_fields(&result).as_object() {
        for (key, value) in fields {
            row[key] = value.clone();
        }
    }
    usage.args_summary = row.to_string();
    let payload = result
        .text
        .map(|text| {
            json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}})
                .to_string()
        })
        .unwrap_or_default();
    Ok(Emit {
        payload: Value::String(payload),
        format: Format::Lean,
        render_command: Some("hook-wake"),
    })
}

fn parse_hook_stdin(
    args: &[String],
) -> (
    Option<Value>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    PathBuf,
) {
    let declared = HookSuggestArgs::try_parse_from(args.iter())
        .ok()
        .and_then(|a| a.harness)
        .unwrap_or_else(|| "unspecified".to_string());
    let mut input = String::new();
    let parsed = std::io::stdin()
        .read_to_string(&mut input)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&input).ok());
    let (harness, differs) = parsed
        .as_ref()
        .map(|v| harness_of(v, &declared))
        .unwrap_or((declared, None));
    let model = parsed
        .as_ref()
        .and_then(model_of_payload)
        .map(str::to_string);
    let text_of = |key: &str| {
        parsed
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let session_id = text_of("session_id");
    let root = text_of("cwd").map(PathBuf::from).unwrap_or_else(cwd);
    (parsed, harness, differs, model, session_id, root)
}

/// `PreCompact` (`hook-snap`): seed the session's open background work into the local seed
/// file and write the session's one `seed` event (#41: the held role or `(none)`) plus, when
/// it has active snap items to carry forward, one zero-item snap, then print the summary
/// instructions (#21 §3.1) built from one re-read of the local file after the core returns
/// -- on every path -- or nothing when there is no note and no open work. A dispatched run
/// (#41 §4: `sdk-*` entrypoint or `CORT_WAKE_CLAIM=0`) writes no database event. Exit 0.
fn cmd_hook_snap(
    args: &[String],
    usage: &mut UsageEvent,
    started: Instant,
) -> Result<Emit, CortError> {
    let (parsed, harness, differs, model, session_id, root) = parse_hook_stdin(args);
    let mut watchdog_row = hook_row("watchdog", &harness, differs.as_deref(), model.as_deref());
    watchdog_row["v"] = json!(1);
    let _ = END_WATCHDOG_ROW.set(watchdog_row);
    usage.project_id = std::fs::canonicalize(&root)
        .ok()
        .and_then(|p| p.to_str().map(project_id_for));
    if let Some(project) = &usage.project_id {
        let _ = END_WATCHDOG_PROJECT.set(project.clone());
    }
    let transcript_path = parsed
        .as_ref()
        .and_then(|v| v.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let trigger = parsed
        .as_ref()
        .and_then(|v| v.get("trigger"))
        .and_then(Value::as_str)
        .filter(|t| matches!(*t, "manual" | "auto"))
        .map(str::to_string);
    let end = if parsed.is_none() {
        cort::wake::HookEndResult {
            outcome: "failed",
            seed: None,
        }
    } else {
        // #41: the environment is read once at this edge; the core takes values only.
        let headless = cort::afk_local::is_headless(
            std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
            std::env::var("CORT_WAKE_CLAIM").ok().as_deref(),
        );
        let place = cort::handoff_store::detect_place();
        cort::wake::run_snap(
            &root,
            session_id.as_deref(),
            &harness,
            started,
            transcript_path.as_deref(),
            trigger.as_deref(),
            headless,
            &place,
        )
    };
    // The summary text is built after the core returns, on every path (normal, settle,
    // early return, join timeout): one read of the local file the core just wrote (or, after
    // a join timeout, raced). No parsed payload or no session prints nothing (#21 §12.1).
    let (summary, has_note) = if parsed.is_some() {
        session_id.as_deref().map_or_else(
            || (String::new(), false),
            |session| cort::wake::snap_summary_for_session(&cort::data_dir::data_dir(), session),
        )
    } else {
        (String::new(), false)
    };
    let summary_bytes = summary.len();
    let mut row = hook_row(end.outcome, &harness, differs.as_deref(), model.as_deref());
    row["v"] = json!(1);
    if let Some(seed) = &end.seed {
        if let Value::Object(fields) = seed.row_fields() {
            row.as_object_mut()
                .expect("hook_row builds an object")
                .extend(fields);
        }
    }
    // Hook-snap only (#21 §3.1): never in the shared `SeedCounts::row_fields`.
    row["note"] = json!(usize::from(has_note));
    row["summary_bytes"] = json!(summary_bytes);
    usage.args_summary = row.to_string();
    Ok(Emit {
        payload: json!(summary),
        format: Format::Lean,
        render_command: Some("hook-snap"),
    })
}

/// `SessionEnd` (`hook-sleep`): write a sleep with its last snap's items marked `unhandled`
/// only when its last handoff event is not already a sleep, plus its seeded items not already
/// in the session's latest sleep for each role it still holds — seeded items are slept even
/// when the last handoff event is already a sleep (leaving out items another session already
/// adopted or dropped) — and release every lease the session holds, all in one pipeline. No
/// empty sleep is written when the session never snapped, has no seed items to hand over, or
/// has nothing left to hand over.
fn cmd_hook_sleep(
    args: &[String],
    usage: &mut UsageEvent,
    started: Instant,
) -> Result<Emit, CortError> {
    let (parsed, harness, differs, model, session_id, root) = parse_hook_stdin(args);
    let mut watchdog_row = hook_row("watchdog", &harness, differs.as_deref(), model.as_deref());
    watchdog_row["v"] = json!(1);
    let _ = END_WATCHDOG_ROW.set(watchdog_row);
    usage.project_id = std::fs::canonicalize(&root)
        .ok()
        .and_then(|p| p.to_str().map(project_id_for));
    if let Some(project) = &usage.project_id {
        let _ = END_WATCHDOG_PROJECT.set(project.clone());
    }
    let transcript_path = parsed
        .as_ref()
        .and_then(|v| v.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let end = if parsed.is_none() {
        cort::wake::HookEndResult {
            outcome: "failed",
            seed: None,
        }
    } else {
        // #41: the environment is read once at this edge; the core takes values only.
        let headless = cort::afk_local::is_headless(
            std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
            std::env::var("CORT_WAKE_CLAIM").ok().as_deref(),
        );
        let place = cort::handoff_store::detect_place();
        cort::wake::run_sleep(
            &root,
            session_id.as_deref(),
            model.as_deref(),
            &harness,
            started,
            transcript_path.as_deref(),
            headless,
            &place,
        )
    };
    let mut row = hook_row(end.outcome, &harness, differs.as_deref(), model.as_deref());
    row["v"] = json!(1);
    if let Some(seed) = &end.seed {
        if let Value::Object(fields) = seed.row_fields() {
            row.as_object_mut()
                .expect("hook_row builds an object")
                .extend(fields);
        }
    }
    usage.args_summary = row.to_string();
    Ok(Emit {
        payload: json!({}),
        format: Format::Lean,
        render_command: Some("hook-sleep"),
    })
}

/// `PostCompact` after a manual `/compact` (`hook-continue`, #40). A session compacted by hand
/// stops at the prompt, and no hook's context starts a turn; an `asyncRewake` entry that exits 2
/// does. The payload is the notice for stderr, empty for "stay idle"; `main` turns it into the
/// exit code. An automatic compact continues by itself, and a dispatched run is nobody's idle
/// session, so neither wakes. Reads one local file; no network.
fn cmd_hook_continue(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let (parsed, harness, differs, model, session_id, root) = parse_hook_stdin(args);
    usage.project_id = std::fs::canonicalize(&root)
        .ok()
        .and_then(|p| p.to_str().map(project_id_for));
    let env = |name: &str| std::env::var(name).ok();
    let mut notice = String::new();
    let outcome = if parsed.is_none() {
        "failed"
    } else if parsed.as_ref().and_then(|v| v["trigger"].as_str()) != Some("manual") {
        "not_manual"
    } else if cort::afk_local::is_headless(
        env("CLAUDE_CODE_ENTRYPOINT").as_deref(),
        env("CORT_WAKE_CLAIM").as_deref(),
    ) {
        "headless"
    } else if let Some(session) = &session_id {
        match cort::zoneout::continue_notice(&cort::data_dir::data_dir(), session) {
            Some(text) => {
                notice = text;
                "woken"
            }
            None => "no_next",
        }
    } else {
        "no_session_id"
    };
    let mut row = hook_row(outcome, &harness, differs.as_deref(), model.as_deref());
    row["v"] = json!(1);
    usage.args_summary = row.to_string();
    Ok(Emit {
        payload: json!(notice),
        format: Format::Lean,
        render_command: Some("hook-continue"),
    })
}

// The wake hook's own pair, published the same way and for the same reason.
static WAKE_WATCHDOG_ROW: OnceLock<Value> = OnceLock::new();
static WAKE_WATCHDOG_PROJECT: OnceLock<String> = OnceLock::new();
static END_WATCHDOG_ROW: OnceLock<Value> = OnceLock::new();
static END_WATCHDOG_PROJECT: OnceLock<String> = OnceLock::new();

// Published separately so a stall resolving the project cannot hide already parsed fields.
static RECALL_WATCHDOG_ROW: OnceLock<Value> = OnceLock::new();
static RECALL_WATCHDOG_PROJECT: OnceLock<String> = OnceLock::new();

/// Work `main` runs after the command's stdout is written and its usage row recorded, and only
/// when the main path (not the recall watchdog) owns the exit: the reminder snapshot and
/// shown-set writes of `hook-recall`.
type AfterOutput = Box<dyn FnOnce() + Send>;
static AFTER_OUTPUT: std::sync::Mutex<Option<AfterOutput>> = std::sync::Mutex::new(None);

fn set_after_output(action: AfterOutput) {
    if let Ok(mut slot) = AFTER_OUTPUT.lock() {
        *slot = Some(action);
    }
}

/// The coordinator ask this run prints (afk §4). Apart from `AFTER_OUTPUT`: it is spent only when
/// the output was really written, and at once, before any slower write can outlast the watchdog.
static SHOWN_ASK: std::sync::Mutex<Option<cort::afk_local::Ask>> = std::sync::Mutex::new(None);

fn set_shown_ask(ask: Option<cort::afk_local::Ask>) {
    if let Ok(mut slot) = SHOWN_ASK.lock() {
        *slot = ask;
    }
}

fn commit_shown_ask() {
    if let Some(ask) = SHOWN_ASK.lock().ok().and_then(|mut slot| slot.take()) {
        ask.commit();
    }
}

fn run_after_output() {
    let action = AFTER_OUTPUT.lock().ok().and_then(|mut slot| slot.take());
    if let Some(action) = action {
        action();
    }
}

/// What a prompt-time reminder pick found: the `usage.db` outcome, the text to print (if any),
/// the keys to record once it is printed, and the number of reminder lines in it (0 for the stale
/// notice).
struct PromptPick {
    outcome: &'static str,
    text: Option<String>,
    keys: Vec<cort::remind_snapshot::ShownKey>,
    lines: usize,
}

impl PromptPick {
    fn silent(outcome: &'static str) -> Self {
        PromptPick {
            outcome,
            text: None,
            keys: Vec::new(),
            lines: 0,
        }
    }
}

/// The one selection both prompt-time paths run (`hook-remind`, and Kimi's later prompts through
/// `hook-recall`): from the local snapshot and the session's shown set only -- no network, no
/// memory config.
fn pick_prompt_reminders(root: &Path, session_id: &str, now_ns: i128) -> PromptPick {
    use cort::remind_snapshot as snap;
    let dir = cort::data_dir::data_dir();
    cort::hook_trace::phase("git");
    let project = match cort::memory_store::session_project_ids(root) {
        Ok(ids) => ids.0,
        Err(cort::memory_store::SessionProjectError::NoProject) => {
            return PromptPick::silent("no_project")
        }
        Err(cort::memory_store::SessionProjectError::Failed(_)) => {
            return PromptPick::silent("failed")
        }
    };
    cort::hook_trace::phase("reminders");
    let Some(snapshot) = snap::read_snapshot(&dir, &project) else {
        return PromptPick::silent("no_snapshot");
    };
    let shown = snap::read_shown(&dir, session_id);
    let read_at = snapshot.read_at_ns();
    if snap::is_stale(read_at, now_ns) {
        let key = snap::stale_key(read_at);
        if shown.contains(&key) {
            return PromptPick::silent("none");
        }
        return PromptPick {
            outcome: "stale_snapshot",
            text: Some(cort::hook_recall::render_stale_snapshot(read_at)),
            keys: vec![key],
            lines: 0,
        };
    }
    let selected = snap::select_unshown(&snapshot, &shown, now_ns);
    match cort::hook_recall::render_prompt_reminders(&selected, read_at, now_ns) {
        Some((text, keys)) => PromptPick {
            outcome: "shown",
            lines: keys.len(),
            text: Some(text),
            keys,
        },
        None => PromptPick::silent("none"),
    }
}

/// Kimi's later prompts: the pick above, as text, keys and line count. `None`: stay silent.
fn later_prompt_reminders(
    root: &Path,
    session_id: &str,
    now_ns: i128,
) -> Option<(String, Vec<cort::remind_snapshot::ShownKey>, usize)> {
    let pick = pick_prompt_reminders(root, session_id, now_ns);
    Some((pick.text?, pick.keys, pick.lines))
}

/// `UserPromptSubmit` for Claude Code and Codex: reminders from the local snapshot that entered their
/// window since they were last shown in this session. Reads no memory config and makes no
/// network call; every failure is empty stdout with exit 0, because a non-zero exit would block
/// the user's prompt. Each step that can stall is a `hook_trace` phase.
fn cmd_hook_remind(
    args: &[String],
    usage: &mut UsageEvent,
    started: Instant,
) -> Result<Emit, CortError> {
    let declared = HookSuggestArgs::try_parse_from(args.iter())
        .ok()
        .and_then(|a| a.harness)
        .unwrap_or_else(|| "unspecified".to_string());
    cort::hook_trace::begin(&declared, started);
    cort::hook_trace::phase("stdin");
    let mut input = String::new();
    let parsed = std::io::stdin()
        .read_to_string(&mut input)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&input).ok());
    let (harness, differs) = parsed
        .as_ref()
        .map(|v| harness_of(v, &declared))
        .unwrap_or((declared, None));
    let model = parsed.as_ref().and_then(model_of_payload);
    let session_id: Option<String> = parsed
        .as_ref()
        .and_then(|v| v.get("session_id"))
        .and_then(Value::as_str)
        .and_then(|s| cort::handoff::normalize_identity("session", s).ok());
    let root = parsed
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(cwd);
    usage.project_id = std::fs::canonicalize(&root)
        .ok()
        .and_then(|p| p.to_str().map(project_id_for));
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    let pick = match (&parsed, session_id.as_deref()) {
        (None, _) => PromptPick::silent("failed"),
        (Some(_), None) => PromptPick::silent("missing_session_id"),
        (Some(_), Some(id)) => pick_prompt_reminders(&root, id, now_ns),
    };
    // The zoneout nudge is decided apart from the reminders (#21 §3.2): none of the pick's
    // early returns suppresses it.
    cort::hook_trace::phase("nudge");
    let nudge = session_id
        .as_deref()
        .filter(|_| harness == "claude-code")
        .and_then(|id| {
            let transcript = parsed
                .as_ref()
                .and_then(|v| v.get("transcript_path"))
                .and_then(Value::as_str);
            cort::zoneout::nudge(&cort::data_dir::data_dir(), id, transcript)
        });
    // Coming back (afk §4): local files only, apart from the reminders' early returns too.
    cort::hook_trace::phase("afk");
    let prompt = parsed
        .as_ref()
        .and_then(|v| v.get("prompt"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").ok();
    let wake_claim = std::env::var("CORT_WAKE_CLAIM").ok();
    let dot_return = std::env::var("CORT_AFK_DOT_RETURN").ok();
    let back = cort::afk_local::on_prompt(
        &cort::data_dir::data_dir(),
        &cort::afk_local::PromptInput {
            session: session_id.as_deref(),
            prompt,
            harness: &harness,
            entrypoint: entrypoint.as_deref(),
            wake_claim: wake_claim.as_deref(),
            dot_return: dot_return.as_deref(),
        },
        || {
            cort::memory_store::session_project_ids(&root)
                .ok()
                .map(|ids| ids.0)
        },
        now_ns,
        &mut cort::afk_local::DetachedMaybeBack,
    );
    let mut row = hook_row(pick.outcome, &harness, differs.as_deref(), model);
    row["reminders_shown"] = json!(pick.lines);
    row["afk_state"] = json!(back.state);
    row["afk_prefixed"] = json!(u8::from(back.prefixed));
    row["afk_headless"] = json!(u8::from(back.headless));
    row["afk_maybe_back_spawned"] = json!(u8::from(back.spawned));
    row["afk_explicit_return"] = json!(u8::from(back.explicit_return));
    row["zoneout_nudged"] = json!(u8::from(nudge.is_some()));
    cort::hook_trace::annotate_slow(&mut row);
    cort::hook_trace::phase("output");
    usage.args_summary = row.to_string();
    if let (Some(id), false) = (session_id, pick.keys.is_empty()) {
        let data = cort::data_dir::data_dir();
        let keys = pick.keys;
        set_after_output(Box::new(move || {
            let _ = cort::remind_snapshot::append_shown(&data, &id, &keys);
        }));
    }
    set_shown_ask(back.ask);
    // Reminders, then the supervisor lines, then the nudge, an empty line between.
    let back = (!back.lines.is_empty()).then(|| back.lines.join("\n"));
    let parts: Vec<String> = [pick.text, back, nudge]
        .into_iter()
        .flatten()
        .map(|part| part.trim_end().to_string())
        .collect();
    let text = (!parts.is_empty()).then(|| parts.join("\n\n"));
    let payload = text
        .map(|text| {
            json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": text}})
                .to_string()
        })
        .unwrap_or_default();
    Ok(Emit {
        payload: Value::String(payload),
        format: Format::Lean,
        render_command: Some("hook-remind"),
    })
}

/// Recall reads shared memory without waiting on a local writer.
fn cmd_hook_recall(
    args: &[String],
    usage: &mut UsageEvent,
    started: Instant,
) -> Result<Emit, CortError> {
    let declared = HookSuggestArgs::try_parse_from(args.iter())
        .ok()
        .and_then(|a| a.harness)
        .unwrap_or_else(|| "unspecified".to_string());
    let mut input = String::new();
    let parsed = std::io::stdin()
        .read_to_string(&mut input)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&input).ok());
    let (harness, differs) = parsed
        .as_ref()
        .map(|v| harness_of(v, &declared))
        .unwrap_or((declared, None));
    let model = parsed.as_ref().and_then(model_of_payload);
    let _ = RECALL_WATCHDOG_ROW.set(hook_row("watchdog", &harness, differs.as_deref(), model));
    let prompt = parsed
        .as_ref()
        .and_then(|v| v.get("hook_event_name"))
        .and_then(Value::as_str)
        == Some("UserPromptSubmit");
    // The environment is read once here, at the edge: a dispatched run (sdk- entrypoint or
    // CORT_WAKE_CLAIM=0) neither shows nor spends the coordinator ask line.
    let headless = cort::afk_local::is_headless(
        std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
        std::env::var("CORT_WAKE_CLAIM").ok().as_deref(),
    );
    // Read on every path: the shown-set files are keyed by it, SessionStart included.
    let session_id: Option<String> = parsed
        .as_ref()
        .and_then(|v| v.get("session_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let skip = if prompt {
        match session_id.as_deref() {
            None => Some("missing_session_id"),
            Some(id) => match cort::hook_recall::claim_prompt_session(id) {
                Ok(true) => None,
                Ok(false) => Some("already_injected"),
                Err(_) => Some("marker_unavailable"),
            },
        }
    } else {
        None
    };
    // SessionStart, or Kimi's first prompt (the marker was just claimed): the run that replaces
    // the session's shown set.
    let session_start = !prompt || skip.is_none();
    let root = parsed
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(cwd);
    usage.project_id = std::fs::canonicalize(&root)
        .ok()
        .and_then(|p| p.to_str().map(project_id_for));
    if let Some(project) = &usage.project_id {
        let _ = RECALL_WATCHDOG_PROJECT.set(project.clone());
    }
    // Optional-block fields for the usage row, set whenever the shared database was read.
    let mut session_fields: Vec<(&str, Value)> = Vec::new();
    // One clock for the whole run: the folds inside the read and the renderer cannot disagree
    // about which day it is.
    // Also the snapshot's `read_at`: taken before the network read is sent, so a slower recall
    // never looks newer than a `cort remind` that read after it started.
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    // Written to disk only after stdout and the usage row, by `main` (see `AFTER_OUTPUT`).
    let mut recalled: Option<(cort::memory_store::SessionRecall, String)> = None;
    let mut pending_ask: Option<cort::afk_local::Ask> = None;
    let mut printed_keys: Vec<cort::remind_snapshot::ShownKey> = Vec::new();
    let mut later_keys: Vec<cort::remind_snapshot::ShownKey> = Vec::new();
    let mut later_shown: Option<usize> = None;
    let (outcome, content, count, notes_count) = if let Some(outcome) = skip {
        let mut content = None;
        if let (true, "already_injected", Some(id)) = (prompt, outcome, session_id.as_deref()) {
            let (text, keys, shown) = match later_prompt_reminders(&root, id, now_ns) {
                Some((text, keys, shown)) => (Some(text), keys, shown),
                None => (None, Vec::new(), 0),
            };
            content = text;
            later_keys = keys;
            later_shown = Some(shown);
        }
        (outcome, content, 0, 0)
    } else if parsed.is_none() {
        ("failed", None, 0, 0)
    } else {
        let mut integrity: Option<String> = None;
        let read = (|| {
            let Some((url, token)) = cort::memory_store::session_config().map_err(|_| "failed")?
            else {
                return Err("not_configured");
            };
            let projects =
                cort::memory_store::session_project_ids(&root).map_err(|error| match error {
                    cort::memory_store::SessionProjectError::NoProject => "no_project",
                    cort::memory_store::SessionProjectError::Failed(_) => "failed",
                })?;
            // #28: remember this session's project locally for a later bare-directory
            // start. Silent on any failure; only a payload session is recorded.
            if let Some(id) = session_id.as_deref() {
                cort::project_candidates::record_session_project(
                    &cort::data_dir::data_dir(),
                    id,
                    &projects.0,
                    &root,
                );
            }
            let remaining = cort::remote::RECALL_DEADLINE.saturating_sub(started.elapsed());
            if remaining < Duration::from_millis(200) {
                cort::remote::network_budget_exhausted();
                return Err("remote_timeout");
            }
            let configured = std::env::var("CORT_RECALL_TIMEOUT_MS").ok();
            #[allow(unused_mut)]
            let mut transport: Box<dyn cort::remote::Transport> =
                Box::new(cort::remote::RecallTransport {
                    started,
                    max_timeout: cort::remote::recall_timeout(configured.as_deref()),
                });
            // The wake tests' file-backed database stands in for the server (debug builds).
            #[cfg(debug_assertions)]
            if let Ok(path) = std::env::var("CORT_TEST_WAKE_SQLITE_DB") {
                transport = Box::new(
                    cort::remote::SqliteTransport::open(Path::new(&path)).map_err(|_| "failed")?,
                );
            }
            let db =
                cort::remote::RemoteDb::new(&url, token, transport).map_err(|e| match e.kind {
                    cort::remote::ErrorKind::Blocked => "remote_blocked",
                    cort::remote::ErrorKind::Timeout => "remote_timeout",
                    _ => "remote_unreachable",
                })?;
            cort::memory_store::session_recall_with(
                &root,
                &db,
                cort::usage::machine_id(),
                (&projects.0, &projects.1),
                started,
                now_ns,
            )
            .map(|session| (session, projects.0.clone()))
            .map_err(|error| {
                let (outcome, detail) = cort::hook_recall::session_error_outcome(&error);
                integrity = detail;
                outcome
            })
        })();
        match read {
            Ok((session, project)) => {
                let rendered = cort::hook_recall::render_session(&session, now_ns);
                session_fields =
                    cort::hook_recall::session_usage_fields(&session, rendered.as_ref());
                if let Some(rendered) = &rendered {
                    printed_keys = rendered.reminder_keys.clone();
                }
                // The coordinator's ask (afk §4), under the presence line that heads the block.
                // Peeked while rendering, spent only after the output is written (below):
                // a watchdog win or an unrendered block spends nothing.
                let ask = match (&session.afk, session_id.as_deref()) {
                    (cort::afk::PresenceRead::Known(status), Some(id)) if !headless => {
                        cort::afk_local::peek_ask_for(
                            &cort::data_dir::data_dir(),
                            &project,
                            id,
                            status,
                        )
                    }
                    _ => None,
                };
                recalled = Some((session, project));
                match rendered.map(|mut rendered| {
                    if ask.is_some() {
                        let at = rendered.text.find('\n').unwrap_or(rendered.text.len());
                        rendered
                            .text
                            .insert_str(at, &format!("\n{}", cort::afk_local::ASK_LINE));
                        pending_ask = ask;
                    }
                    rendered
                }) {
                    Some(rendered) => (
                        "injected",
                        Some(rendered.text),
                        rendered.entries,
                        rendered.notes,
                    ),
                    None => ("none", None, 0, 0),
                }
            }
            Err(outcome) => (
                outcome,
                cort::hook_recall::failure_line(outcome, integrity.as_deref()),
                0,
                0,
            ),
        }
    };
    let mut row = hook_row(outcome, &harness, differs.as_deref(), model);
    cort::hook_recall::add_network_timings(&mut row, outcome, cort::remote::network_snapshot());
    if !session_fields.iter().any(|(key, _)| *key == "afk_line") {
        // No shared read reached the presence table this run: the state is unknown, and the
        // row says so rather than omitting the field a read row always carries.
        session_fields.push(("afk_line", json!("unknown")));
    }
    if outcome == "injected" {
        row["entries"] = json!(count);
        row["notes"] = json!(notes_count);
    }
    if let Some(shown) = later_shown {
        row["reminders_shown"] = json!(shown);
    }
    for (key, value) in session_fields {
        row[key] = value;
    }
    usage.args_summary = row.to_string();
    // Disk writes wait until stdout and the usage row are done; the watchdog skips them by
    // winning the claim first. Every error in them is ignored.
    let data = cort::data_dir::data_dir();
    if outcome == "already_injected" {
        if let (Some(id), false) = (session_id.clone(), later_keys.is_empty()) {
            set_after_output(Box::new(move || {
                let _ = cort::remind_snapshot::append_shown(&data, &id, &later_keys);
            }));
        }
    } else if session_start
        && (session_id.is_some() || recalled.is_some())
        // No project or no memory config: no reminders to track, so no shown-set file.
        && !matches!(outcome, "no_project" | "not_configured" | "failed")
    {
        let project = recalled.as_ref().map(|(_, project)| project.clone());
        let session = recalled.map(|(session, _)| session);
        set_after_output(Box::new(move || {
            cort::memory_store::persist_recall_reminders(
                &data,
                project.as_deref(),
                session_id.as_deref(),
                true,
                session.as_ref(),
                &printed_keys,
                now_ns,
            );
        }));
    }
    // Only an ask whose line was rendered into the block.
    set_shown_ask(pending_ask);
    let payload = content
        .map(|text| {
            if prompt {
                json!({"message": text}).to_string()
            } else {
                json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}}).to_string()
            }
        })
        .unwrap_or_default();
    Ok(Emit {
        payload: Value::String(payload),
        format: Format::Lean,
        render_command: Some("hook-recall"),
    })
}

/// How long `cort projects` will wait for git before deciding it cannot tell.
///
/// `git rev-parse HEAD` is milliseconds on a warm local checkout and can be seconds on a network
/// mount or a cold worktree. The screen walks every project on the machine, and a `rev-parse` that
/// hangs would hold the whole report behind one unreachable checkout. Timing out is neither fresh
/// nor stale -- the row says `stale: null`, because a project that cannot be checked is not a
/// project that is fresh. The hooks no longer use this: `hook-suggest` stopped probing the index
/// when its suggestion was removed, and `hook-refresh` reaches git only through
/// `incremental_index`'s candidate set.
const HOOK_GIT_BUDGET_MS: u64 = 400;

/// `git rev-parse HEAD`, abandoned if it does not answer inside the budget.
///
/// The worker thread is left running when it times out. That is deliberate and bounded: the caller
/// (`cort projects`) is a one-shot command whose output does not depend on the abandoned thread,
/// and the alternative -- killing a child mid-`rev-parse` -- buys nothing.
fn git_head_quickly(root: &Path) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(git_head_of(&root));
    });
    rx.recv_timeout(std::time::Duration::from_millis(HOOK_GIT_BUDGET_MS))
        .ok()
        .flatten()
}

/// Wiring the PreToolUse hook into a Claude Code `settings.json`. `install.sh` calls this so the
/// hook ships with the skill instead of being a separate thing to remember per agent home; it is
/// not a verb anyone types either. `--remove` is what `install.sh --uninstall` calls.
fn map_json_settings_err(e: settings::SettingsError) -> CortError {
    match e {
        settings::SettingsError::Unparsable(m) => {
            CortError::new("bad_settings", json!({ "message": m }))
        }
        settings::SettingsError::Io(io) => {
            CortError::new("file_not_found", json!({ "message": io.to_string() }))
        }
    }
}

fn map_toml_settings_err(e: settings_toml::SettingsError) -> CortError {
    match e {
        settings_toml::SettingsError::Unparsable(m) => {
            CortError::new("bad_settings", json!({ "message": m }))
        }
        settings_toml::SettingsError::Io(io) => {
            CortError::new("file_not_found", json!({ "message": io.to_string() }))
        }
        e @ settings_toml::SettingsError::Unsupported(_) => {
            CortError::new("bad_flag", json!({ "message": e.to_string() }))
        }
    }
}

/// Which merge owns a settings file.
///
/// Extension alone answered this while `.toml` named exactly one harness (Codex; Claude Code and
/// Grok share one `settings.json`, `docs/2026-09-02-hook-wiring-correction.md` §6). Kimi's file is
/// also `config.toml`, with a shape that is not Codex's, so the extension rule survives only as the
/// default and Kimi has to name itself with `--format kimi`. The alternative -- sniffing the path
/// for `.kimi-code` -- would hang the answer on a string nobody controls, since `KIMI_CODE_HOME`
/// can point anywhere; `install.sh` already names all three files, so it can name the three formats.
#[derive(Clone, Copy, PartialEq)]
enum SettingsFormat {
    Json,
    CodexToml,
    KimiToml,
}

fn settings_format(
    path: Option<&Path>,
    declared: Option<&str>,
) -> Result<SettingsFormat, CortError> {
    match declared {
        None => Ok(
            if path.and_then(|p| p.extension()).and_then(|e| e.to_str()) == Some("toml") {
                SettingsFormat::CodexToml
            } else {
                SettingsFormat::Json
            },
        ),
        Some("json") => Ok(SettingsFormat::Json),
        Some("codex") => Ok(SettingsFormat::CodexToml),
        Some("kimi") => Ok(SettingsFormat::KimiToml),
        Some(other) => Err(CortError::new(
            "bad_flag",
            json!({ "message": format!("--format must be json, codex or kimi, not `{other}`") }),
        )),
    }
}

/// Where each dialect lives when `--settings` did not say. Each harness owns its own home variable
/// (`CLAUDE_SKILL_HOME`, `CODEX_HOME`, `KIMI_CODE_HOME`), so the message names the one that would
/// have answered rather than a generic "no HOME".
fn default_settings_path_for(fmt: SettingsFormat) -> Result<PathBuf, CortError> {
    let (path, vars, file) = match fmt {
        SettingsFormat::Json => (
            settings::default_settings_path(),
            "HOME or CLAUDE_SKILL_HOME",
            "settings.json",
        ),
        SettingsFormat::CodexToml => (
            settings_toml::default_settings_path(),
            "HOME or CODEX_HOME",
            "Codex config.toml",
        ),
        SettingsFormat::KimiToml => (
            settings_kimi::default_settings_path(),
            "HOME or KIMI_CODE_HOME",
            "Kimi config.toml",
        ),
    };
    path.ok_or_else(|| {
        CortError::new(
            "file_not_found",
            json!({ "message": format!("no {vars} to resolve {file} from") }),
        )
    })
}

/// Every hook entry that ships, in one place.
///
/// `install.sh` used to hold this table in bash and restate four things the binary already knew on
/// every call (`install.sh:542`): the settings path per harness, the `--format`/`--harness` pairing,
/// the event-to-subcommand mapping, and then a `sed` that re-parsed cort's own JSON reply. Bash's
/// copy was the one that shipped, so the Rust copy was never exercised and rotted -- which is
/// exactly how `--status --format kimi` came to answer `wired: false` about a file that was never
/// Kimi's. Two implementations of one rule, and the untested one is always the one that is wrong.
///
/// The same rule the hook's own history keeps paying for: a settings *parser* may be plural (one
/// module per dialect), because each speaks a different file format. The table that says which
/// harness reads which file, through which format, and which subcommand each event runs may not.
const HOOK_TARGETS: [(SettingsFormat, &str); 3] = [
    // The names come from `cort::settings::HOOK_HARNESSES` — the one home for the list
    // (`entry_shape_ok` dispatches on the same indices), not a second copy here.
    (SettingsFormat::Json, cort::settings::HOOK_HARNESSES[0]),
    (SettingsFormat::CodexToml, cort::settings::HOOK_HARNESSES[1]),
    (SettingsFormat::KimiToml, cort::settings::HOOK_HARNESSES[2]),
];

/// Wire, unwire or report every entry in `HOOK_TARGETS` in one call.
///
/// `--command-prefix` is required rather than defaulted, and that is not a convenience. The default
/// for a single `--command` is `current_exe()`, which inside the installed layout resolves to
/// `~/.local/share/cortexyoung/cort/cort` -- the real binary behind the shim. But `install.sh`
/// wires, and `check_hook_at` verifies, the *shim* at `~/.cargo/bin/cort`; a command naming the
/// real binary would read as "wired to a different binary" and fail `--check` on every machine.
/// Only the installer knows which of the two it wants named, so it has to say.
fn hook_install_all(a: &HookInstallArgs) -> Result<Emit, CortError> {
    let mut rows: Vec<Value> = Vec::new();
    for (fmt, harness) in HOOK_TARGETS {
        let path = default_settings_path_for(fmt)?;
        for &event in cort::settings::events_for(harness) {
            let mut row = json!({
                "harness": harness,
                "event": event.flag_name(),
                "settings": path.to_string_lossy(),
            });
            if a.status {
                let (wired, trusted) = status_of_entry(fmt, &path, event);
                row["wired"] = json!(wired.is_some());
                row["command"] = json!(wired);
                row["trusted"] = json!(trusted);
            } else if a.remove {
                // Removal takes all events at once in every dialect, so it runs once per file and
                // later events report what the first one did rather than re-editing.
                if event == cort::settings::HookEvent::Suggest {
                    match remove_from(fmt, &path) {
                        Ok(out) => {
                            row["change"] = json!(out.change.as_str());
                            row["backup"] =
                                json!(out.backup.map(|b| b.to_string_lossy().into_owned()));
                        }
                        Err(e) => row["error"] = json!(e.to_string()),
                    }
                } else {
                    row["change"] = json!("covered_by_pre");
                }
            } else {
                let Some(prefix) = a.command_prefix.as_deref() else {
                    return Err(CortError::new(
                        "bad_flag",
                        json!({ "message": "--all needs --command-prefix <path to the cort the harness should run>" }),
                    ));
                };
                let command = format!("{prefix} {} --harness {harness}", event.subcommand());
                match install_into(fmt, &path, &command, event) {
                    Ok(out) => {
                        row["command"] = json!(command);
                        row["change"] = json!(out.change.as_str());
                        row["backup"] = json!(out.backup.map(|b| b.to_string_lossy().into_owned()));
                    }
                    // One target's failure is reported and the rest still deploy. Independent
                    // calls had that property for free and it is worth keeping: a machine with an
                    // unparsable Codex config should still get its Claude Code hook.
                    Err(e) => row["error"] = json!(e.to_string()),
                }
            }
            rows.push(row);
        }
    }
    let mut payload = json!({ "entries": rows });
    payload["codex_sidecar"] = codex_sidecar_report(a);
    if a.lean {
        return Ok(Emit {
            render_command: Some("hook-install-all-lean"),
            format: Format::Lean,
            payload: json!({ "lean": render_hook_entries_lean(&payload) }),
        });
    }
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload,
    })
}

/// One tab-separated line per entry: `harness  event  outcome  settings  detail  command`.
///
/// This exists so the installer stops re-parsing our JSON with `sed` (`install.sh:546`). A regex
/// over a serialised object is a second parser for a format we own, it is the one nobody tests, and
/// a field that grows a newline or a nested object silently changes what it captures. Five fields,
/// no quoting rules, `while IFS=$'\t' read` on the other side.
fn render_hook_entries_lean(payload: &Value) -> String {
    let mut out = String::new();
    let Some(entries) = payload.get("entries").and_then(Value::as_array) else {
        return out;
    };
    for e in entries {
        let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("");
        let outcome = if e.get("error").is_some() {
            "error"
        } else if let Some(c) = e.get("change").and_then(Value::as_str) {
            c
        } else if e.get("wired").and_then(Value::as_bool) == Some(true) {
            "wired"
        } else if e.get("wired").is_some() {
            "not_wired"
        } else {
            "unknown"
        };
        let detail = if let Some(err) = e.get("error").and_then(Value::as_str) {
            err.replace(['\t', '\n'], " ")
        } else if let Some(t) = e.get("trusted").and_then(Value::as_bool) {
            format!("trusted={t}")
        } else {
            String::new()
        };
        // `command` is last because it is the field with spaces in it, and it is present at all so
        // that `--check` can ask "is this wired to the binary I manage?" without reaching back into
        // the JSON -- which is the habit this whole format exists to break. Tabs and newlines are
        // stripped from every field: five separators, and nothing that can invent a sixth.
        //
        // No field is ever empty, and that is not cosmetic. Tab is an IFS *whitespace* character, so
        // `read` collapses a run of them into one delimiter and drops the empty field between --
        // `a\t\tb` reads as two fields, not three. An empty `detail` therefore shifted `command`
        // into `detail` on exactly the rows that had no trust to report, which is how the first
        // version of this passed for Codex and failed for the other two. `-` means empty.
        let clean = |v: &str| {
            let t = v.replace(['\t', '\n'], " ");
            if t.is_empty() {
                "-".to_string()
            } else {
                t
            }
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            clean(s("harness")),
            clean(s("event")),
            outcome,
            clean(s("settings")),
            clean(&detail),
            clean(s("command")),
        ));
    }
    out
}

/// Is the Codex desktop app running? The sweep (`settings_sidecar`) refuses to mutate anything
/// while it is, because the app rewrites `config.toml` wholesale on its way out and its
/// external-agent import-sync can repopulate the sidecar under us.
///
/// `pgrep -x Codex` matches nothing here: the app runs as ChatGPT.app helpers
/// (`Codex Framework.framework/.../Codex (Service)`), so the patterns name the helpers and the
/// main binary by path. They are regular expressions to pgrep — hence the escaped parentheses —
/// and they deliberately do NOT include the bare `codex` CLI: agent sessions run `codex exec`
/// constantly, it reads `config.toml` without ever rewriting `[desktop]`, and gating the sweep on
/// it would gate the sweep on nearly every moment of this machine's working day. pgrep itself
/// missing (non-macOS CI) degrades to "not running", never to an error.
///
/// `CORT_CODEX_RUNNING=0|1` overrides the probe outright — the deterministic escape hatch the
/// integration tests need on a machine like this one, where the app is simply always open.
fn codex_desktop_running() -> bool {
    match std::env::var("CORT_CODEX_RUNNING").as_deref() {
        Ok("1") => return true,
        Ok("0") => return false,
        _ => {}
    }
    const DESKTOP_PATTERNS: [&str; 3] = [
        "Codex Framework.framework",
        "Codex \\(Service\\)",
        "ChatGPT.app/Contents/MacOS/ChatGPT",
    ];
    DESKTOP_PATTERNS.iter().any(|pat| {
        std::process::Command::new("pgrep")
            .args(["-f", pat])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// The sidecar sweep report for one `hook-install --all` invocation, in whichever mode the
/// caller asked for: read-only under `--status`, ours-only under `--remove`, ours plus verified
/// copies (and the sync flag) otherwise. The Codex home and the live Claude settings both come
/// from the same resolvers the per-harness loop used above, so a test's tempdir is honoured
/// end to end.
fn codex_sidecar_report(a: &HookInstallArgs) -> Value {
    let codex_home = cort::settings_toml::default_settings_path()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let Some(codex_home) = codex_home else {
        return json!({ "skipped_reason": "no_codex_home" });
    };
    let mode = if a.status {
        cort::settings_sidecar::SidecarMode::Status
    } else if a.remove {
        cort::settings_sidecar::SidecarMode::Uninstall
    } else {
        cort::settings_sidecar::SidecarMode::Install
    };
    let claude_settings = cort::settings::default_settings_path();
    cort::settings_sidecar::sweep(
        &codex_home,
        claude_settings.as_deref(),
        codex_desktop_running(),
        mode,
    )
    .to_value()
}

fn status_of_entry(
    fmt: SettingsFormat,
    path: &Path,
    event: cort::settings::HookEvent,
) -> (Option<String>, Option<bool>) {
    match fmt {
        SettingsFormat::CodexToml => match settings_toml::installed_entry(path, event) {
            Some((command, trusted)) => (Some(command), Some(trusted)),
            None => (None, None),
        },
        SettingsFormat::KimiToml => (settings_kimi::installed_command(path, event), None),
        SettingsFormat::Json => (settings::installed_command(path, event), None),
    }
}

fn install_into(
    fmt: SettingsFormat,
    path: &Path,
    command: &str,
    event: cort::settings::HookEvent,
) -> Result<cort::settings::Outcome, CortError> {
    match fmt {
        SettingsFormat::CodexToml => {
            settings_toml::install_hook(path, command, event).map_err(map_toml_settings_err)
        }
        SettingsFormat::KimiToml => {
            settings_kimi::install_hook(path, command, event).map_err(map_toml_settings_err)
        }
        SettingsFormat::Json => {
            settings::install_hook(path, command, event).map_err(map_json_settings_err)
        }
    }
}

fn remove_from(fmt: SettingsFormat, path: &Path) -> Result<cort::settings::Outcome, CortError> {
    match fmt {
        SettingsFormat::CodexToml => {
            settings_toml::remove_hook(path).map_err(map_toml_settings_err)
        }
        SettingsFormat::KimiToml => settings_kimi::remove_hook(path).map_err(map_toml_settings_err),
        SettingsFormat::Json => settings::remove_hook(path).map_err(map_json_settings_err),
    }
}

fn cmd_internal_shim(args: &[String], _usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = InternalShimArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("internal-shim", args, &InternalShimArgs::command(), e))?;
    Ok(Emit {
        render_command: Some("internal-shim-lean"),
        format: Format::Lean,
        payload: json!({ "lean": cort::install::render_shim(&a.cort_home) }),
    })
}

fn cmd_internal_ast_grep(_usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let prov = cort::install::ast_grep_provenance();
    Ok(Emit {
        render_command: Some("internal-ast-grep"),
        format: Format::Lean,
        payload: json!({
            "version": prov.version,
            "repo": prov.repo,
            "crate": prov.crate_name,
            "assets": prov.assets.iter().map(|(a, s)| json!([a, s])).collect::<Vec<_>>(),
        }),
    })
}

fn cmd_internal_manifest_keys(_usage: &mut UsageEvent) -> Result<Emit, CortError> {
    Ok(Emit {
        render_command: Some("internal-manifest-keys"),
        format: Format::Lean,
        payload: json!({
            "known": cort::install::MANIFEST_KEYS,
            "legacy": cort::install::MANIFEST_LEGACY_KEYS,
        }),
    })
}

fn cmd_hook_install(args: &[String], _usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = HookInstallArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("hook-install", args, &HookInstallArgs::command(), e))?;
    if a.all {
        return hook_install_all(&a);
    }
    // Format is decided before the path, not after it. The other order defaulted every
    // `--settings`-less invocation to Claude Code's `settings.json` and then read it as whichever
    // dialect `--format` named, so `--status --format kimi` reported `wired: false` against a file
    // that was never Kimi's -- the same false negative as `docs/2026-09-02-hook-wiring-correction.md`,
    // arriving by a different route. `install.sh` always passes `--settings` and so never saw it.
    let declared = a.settings.as_deref().map(Path::new);
    let fmt = settings_format(declared, a.format.as_deref())?;
    let path = match a.settings.as_deref() {
        Some(p) => PathBuf::from(p),
        None => default_settings_path_for(fmt)?,
    };
    let event = match a.event.as_deref() {
        None => cort::settings::HookEvent::Suggest,
        Some(s) => cort::settings::HookEvent::parse(s).ok_or_else(|| {
            CortError::new(
                "bad_flag",
                json!({ "message": format!("--event must be pre, post, session, prompt, wake, snap or sleep, not `{s}`") }),
            )
        })?,
    };
    // The harness for this dialect comes from HOOK_TARGETS, the one table that pairs them.
    let harness = HOOK_TARGETS
        .iter()
        .find(|(f, _)| *f == fmt)
        .map_or("", |(_, h)| *h);
    if !cort::settings::events_for(harness).contains(&event) {
        return Err(CortError::new(
            "bad_flag",
            json!({ "message": format!("{} is not supported for {harness}", event.flag_name()) }),
        ));
    }
    if a.status {
        // `trusted` is `null`, never `false`, wherever the question does not apply: Claude Code and
        // Grok have no trust gate, and a file with no entry of ours has nothing to be trusted. Only
        // a wired Codex entry can answer it, and `false` there is a hook that will not run.
        let (wired, trusted) = match fmt {
            SettingsFormat::CodexToml => match settings_toml::installed_entry(&path, event) {
                Some((command, trusted)) => (Some(command), Some(trusted)),
                None => (None, None),
            },
            SettingsFormat::KimiToml => (settings_kimi::installed_command(&path, event), None),
            SettingsFormat::Json => (settings::installed_command(&path, event), None),
        };
        return Ok(Emit {
            render_command: None,
            format: Format::Json,
            payload: json!({
                "settings": path.to_string_lossy(),
                "wired": wired.is_some(),
                "command": wired,
                "trusted": trusted,
            }),
        });
    }
    if a.remove {
        let out = match fmt {
            SettingsFormat::CodexToml => {
                settings_toml::remove_hook(&path).map_err(map_toml_settings_err)?
            }
            SettingsFormat::KimiToml => {
                settings_kimi::remove_hook(&path).map_err(map_toml_settings_err)?
            }
            SettingsFormat::Json => settings::remove_hook(&path).map_err(map_json_settings_err)?,
        };
        return Ok(Emit {
            render_command: None,
            format: Format::Json,
            payload: json!({
                "settings": path.to_string_lossy(),
                "change": out.change.as_str(),
                "backup": out.backup.map(|b| b.to_string_lossy().into_owned()),
            }),
        });
    }
    // Absolute by default: a hook runs with the harness's environment, not the login shell's, so
    // a bare `cort` is a PATH bet the installer has no reason to take.
    let command = match a.command {
        Some(c) => c,
        None => {
            let exe = std::env::current_exe().map_err(|e| {
                CortError::new("file_not_found", json!({ "message": e.to_string() }))
            })?;
            format!("{} {}", exe.to_string_lossy(), event.subcommand())
        }
    };
    let out =
        match fmt {
            SettingsFormat::CodexToml => settings_toml::install_hook(&path, &command, event)
                .map_err(map_toml_settings_err)?,
            SettingsFormat::KimiToml => settings_kimi::install_hook(&path, &command, event)
                .map_err(map_toml_settings_err)?,
            SettingsFormat::Json => {
                settings::install_hook(&path, &command, event).map_err(map_json_settings_err)?
            }
        };
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload: json!({
            "settings": path.to_string_lossy(),
            "command": command,
            "change": out.change.as_str(),
            "backup": out.backup.map(|b| b.to_string_lossy().into_owned()),
        }),
    })
}

fn cmd_index(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = IndexArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("index", args, &IndexArgs::command(), e))?;
    let bin = pin_bin()?;
    let root = a.root.unwrap_or_else(cwd);
    // Unlike the hooks, a foreground index WAITS (spec §3c: killing user foreground work
    // ranks worse than deferring — "前景動作等鎖,並告知原因"). Bounded retry with the same
    // 30s deadline the upgrader's drain uses; the two deadlines race, and whichever times
    // out first is the one that stands down — both directions are safe. On timeout the
    // index REFUSES (never proceeds unlocked: indexing through a migration mid-flip is the
    // mixed-generation read this whole protocol exists to prevent) with a structured error
    // naming why, so a human reruns instead of guessing.
    //
    // The cache dir is created first so the loop cannot spend 30s retrying a mere
    // missing-directory (open_lock does not mkdir). A cache dir that STILL cannot host a
    // lock file is not an upgrade — the storage layer names it right after, and masking
    // that with `upgrade_in_flight` would be the wrong-diagnosis sin; so that one error
    // proceeds without the guard (today's behavior, and the db open fails immediately).
    let cache = cache_dir();
    let _ = std::fs::create_dir_all(&cache);
    // The background self-healer claims the project's heal lock before anything else, so two
    // stale queries on a big repo cannot rebuild twice: the loser of the flock exits quietly
    // with the row that says it stood down. Held to the end of the function, like the upgrade
    // guard below -- dropping it early would let a second healer race a half-written graph.
    let _heal_guard: Option<std::fs::File> = if a.heal_background {
        match canonicalize_root(&root) {
            Ok(canon) => {
                usage.project_id = Some(canon.project_id.clone());
                let lock = cache.join(format!(".heal-{}.lock", canon.project_id));
                match cort::upgrade::try_exclusive_lock(&lock) {
                    Ok(guard) => {
                        usage.args_summary = json!({"v": 1, "heal": "background"}).to_string();
                        Some(guard)
                    }
                    Err(_) => {
                        usage.args_summary =
                            json!({"v": 1, "heal": "background", "skipped": "busy"}).to_string();
                        return Ok(Emit {
                            render_command: None,
                            format: Format::Json,
                            payload: json!({"heal": "background", "skipped": "busy"}),
                        });
                    }
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };
    // `_guard` reads as unused but is load-bearing: the activity flock releases when this
    // binding drops, at function end. An underscore-prefixed name keeps that lifetime while
    // telling the compiler the value is never read.
    let _guard: Option<cort::upgrade::ActivityGuard> = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match cort::upgrade::try_protected_entry(&cache) {
                Ok(g) => break Some(g),
                Err(cort::upgrade::LockError::LockFileUnavailable) => break None,
                Err(_) if std::time::Instant::now() >= deadline => {
                    return Err(CortError::new(
                        "upgrade_in_flight",
                        json!({
                            "message": "a cort upgrade is in progress and holds the index locks",
                            "next": "re-run `cort index` once the upgrade finishes",
                        }),
                    ));
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
    };
    // `guard` is held from here to the end of the function: across the db open and the index
    // work. There is no early drop — dropping it before `incremental_index` would index
    // through an upgrade that started in the gap.
    let (canon, mut db) = open_project_tracked(&root, usage)?;
    let stats = unwrap_busy(
        with_busy_retry(|| {
            if a.incremental {
                incremental_index(&mut db, &bin, &canon.path, RebuildPolicy::Allow).map_err(IdxWrap)
            } else {
                full_index(&mut db, &bin, &canon.path)
                    .map(|s| cort::incremental::IncrementalIndexResult {
                        mode: "full".into(),
                        files: s.files,
                        chunks: s.chunks,
                        unparsed: s.unparsed,
                        files_examined: 0,
                        files_reindexed: 0,
                        files_skipped: 0,
                        files_removed: 0,
                        relationships: s.relationships,
                        elapsed_ms: s.elapsed_ms,
                    })
                    .map_err(IdxWrap)
            }
        }),
        |w| map_index(w.0),
    )?;
    let payload = if a.incremental && stats.mode == "incremental" {
        json!({
            "mode": "incremental",
            "files_examined": stats.files_examined,
            "files_reindexed": stats.files_reindexed,
            "files_skipped": stats.files_skipped,
            "files_removed": stats.files_removed,
            "relationships": stats.relationships,
            "elapsed_ms": stats.elapsed_ms,
        })
    } else if a.incremental {
        json!({
            "mode": "full",
            "files": stats.files,
            "chunks": stats.chunks,
            "unparsed": stats.unparsed,
            "relationships": stats.relationships,
            "elapsed_ms": stats.elapsed_ms,
        })
    } else {
        json!({
            "files": stats.files,
            "chunks": stats.chunks,
            "unparsed": stats.unparsed,
            "relationships": stats.relationships,
            "elapsed_ms": stats.elapsed_ms,
        })
    };
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload,
    })
}

fn cmd_status(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = RootArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("status", args, &RootArgs::command(), e))?;
    let root = a.root.unwrap_or_else(cwd);
    let canon = match canonicalize_root(&root) {
        Ok(c) => c,
        Err(e) => {
            usage.project_id = Some("_unknown".into());
            return Err(map_index(e));
        }
    };
    usage.project_id = Some(canon.project_id.clone());
    let db_path = db_path_for(&canon.path_str);
    if !db_path.exists() {
        return Ok(Emit {
            render_command: None,
            format: Format::Json,
            payload: json!({
                "project_id": canon.project_id,
                "path": canon.path_str,
                "indexed": false,
            }),
        });
    }
    let db = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| cort::db::classify_sqlite(&e))?;
    // Spec §10 item 1, third instance: this read-only open ran with no busy timeout, so a
    // status poll under a concurrent refresh-hook write reported `storage_busy` for what is
    // contention, not corruption — six in one quarter's log, at ~1,500 refreshes a day.
    // Same 5s the rest of db.rs waits; contention now waits instead of lying.
    db.busy_timeout(std::time::Duration::from_millis(5000))
        .map_err(|e| cort::db::classify_sqlite(&e))?;
    let st = status_of(&db, &canon.path).map_err(map_index)?;
    if !st.indexed {
        return Ok(Emit {
            render_command: None,
            format: Format::Json,
            payload: json!({
                "project_id": st.project_id,
                "path": st.path,
                "indexed": false,
            }),
        });
    }
    let bin = pin_bin()?;
    let stale = compute_stale(&db, &bin, &canon.path, &st.project_id).map_err(map_index)?;
    usage.index_stale = Some(stale.index_is_stale);
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload: json!({
            "project_id": st.project_id,
            "path": st.path,
            "indexed": true,
            "files": st.files,
            "chunks": st.chunks,
            "relationships": st.relationships,
            "extractor_version": st.extractor_version,
            "git_head": st.git_head,
            "last_indexed_at": st.last_indexed_at,
            "index_is_stale": stale.index_is_stale,
            "deleted_files": stale.deleted_files,
            "changed_files": stale.changed_files,
            // `deleted_files` and `changed_files` already say why a *tree* moved. This says why the
            // *index* is owed a full rebuild, which the other two cannot express: an extractor or
            // schema this binary no longer uses leaves both of them empty. Without it a person who
            // runs the obvious command learns that the index is stale and never learns that
            // re-indexing is what fixes it -- which is the whole point of the screen.
            "rebuild_required": stale.rebuild_required,
            // The narrowing fact raw, never folded into `rebuild_required`: it is a property of
            // the working tree and git, so a non-git index whose hashes all match must not read
            // as owed a rebuild. Beside the reasons, this is what the repair hook would decide.
            "candidates_narrowed": stale.candidates_narrowed,
        }),
    })
}

fn cmd_projects(args: &[String], _usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = ProjectsArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("projects", args, &ProjectsArgs::command(), e))?;

    let mut n_drifted = 0u64;
    let mut n_unreadable = 0u64;
    let mut rows: Vec<Value> = Vec::new();

    for entry in list_projects() {
        match entry {
            ProjectEntry::Unreadable { db_path, reason } => {
                n_unreadable += 1;
                rows.push(json!({ "db_path": db_path, "unreadable": reason }));
            }
            ProjectEntry::Indexed(r) => {
                // `stale` is what an installer or a person actually wants to know, and it is only
                // answerable here: the row stores the head it was built at, and the tree knows the
                // head it is on now. `null`, never `false`, when the two cannot be compared -- the
                // directory is gone, it is not a git tree, or `rev-parse` did not answer inside the
                // budget. A project that cannot be checked is not a project that is fresh.
                let exists = Path::new(&r.path).is_dir();
                let stale = match (r.git_head.as_deref(), git_head_quickly(Path::new(&r.path))) {
                    (Some(stored), Some(now)) => Some(stored != now),
                    _ => None,
                };
                let drifted = !cort::indexer::rebuild_reasons_of(
                    r.schema_version.as_deref(),
                    r.extractor_version.as_deref(),
                    r.graph_pending,
                )
                .map_err(map_index)?
                .is_empty();
                // Counted whether or not the directory still exists: the index is readable and
                // it does not match, and that is true regardless of whether anyone can act on it.
                if drifted {
                    n_drifted += 1;
                }
                rows.push(json!({
                    "project_id": r.project_id,
                    "name": r.name,
                    "path": r.path,
                    "git_head": r.git_head,
                    "last_indexed_at": r.last_indexed_at,
                    "db_path": r.db_path,
                    "exists": exists,
                    "stale": stale,
                    "schema_version": r.schema_version,
                    "extractor_version": r.extractor_version,
                    "drifted": drifted,
                }));
            }
        }
    }

    if a.verdict {
        // Drift is a fact; unreadable is the absence of one. A population with both is reported as
        // drifted, because that names the half we know -- and the other number is printed beside it
        // rather than folded into it.
        let word = if n_drifted > 0 {
            "drifted"
        } else if n_unreadable > 0 {
            "unknown"
        } else {
            "compatible"
        };
        return Ok(Emit {
            render_command: Some("projects"),
            format: Format::Lean,
            payload: json!({
                "indexes": word,
                "drifted": n_drifted,
                "unreadable": n_unreadable,
            }),
        });
    }

    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload: Value::Array(rows),
    })
}

fn cmd_delete(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = RootArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("delete", args, &RootArgs::command(), e))?;
    let root = a.root.unwrap_or_else(cwd);
    let canon = match canonicalize_root(&root) {
        Ok(c) => c,
        Err(e) => {
            // A row whose directory is gone is the one most worth deleting, and it is precisely
            // the one whose path cannot be canonicalised. The registry is a scan of the cache
            // directory, so it can still name the row and its database by the path recorded
            // inside it -- fall back to that before refusing.
            let want = root.to_string_lossy().trim_end_matches('/').to_string();
            if let Some(row) = cort::db::list_projects()
                .into_iter()
                .filter_map(|e| match e {
                    ProjectEntry::Indexed(r) => Some(r),
                    ProjectEntry::Unreadable { .. } => None,
                })
                .find(|r| r.path.trim_end_matches('/') == want)
            {
                usage.project_id = Some(row.project_id.clone());
                let r = cort::db::delete_project_db(std::path::Path::new(&row.db_path));
                return Ok(Emit {
                    render_command: None,
                    format: Format::Json,
                    payload: json!({
                        "deleted": r.deleted,
                        "db_path": r.db_path,
                        "path": row.path,
                        "note": "resolved from the project registry: the directory no longer exists",
                    }),
                });
            }
            usage.project_id = Some("_unknown".into());
            return Err(map_index(e));
        }
    };
    usage.project_id = Some(canon.project_id.clone());
    let r = delete_project(&canon.path_str);
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload: json!({ "deleted": r.deleted, "db_path": r.db_path }),
    })
}

fn cmd_impact(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = ImpactArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("impact", args, &ImpactArgs::command(), e))?;
    let symbol = a.symbol.filter(|s| !s.is_empty()).ok_or_else(|| {
        CortError::new(
            "missing_symbol",
            json!({ "hint": "cort impact --symbol <name>" }),
        )
    })?;
    let format = resolve_fmt(a.format.as_deref())?;
    let bin = pin_bin()?;
    let (canon, mut db) = open_project_tracked(&cwd(), usage)?;
    // 查詢即自癒: answer from a cache that is fresh by construction, never assign a rebuild
    // to the caller. See `heal.rs` for the measured reasons and the boundaries.
    let heal = cort::heal::ensure_fresh(&mut db, &bin, &canon.path, &canon.project_id);
    let depth = parse_i64_flag(a.depth.as_deref(), DEFAULT_DEPTH);
    // The busy-retry wrapper: a refresh hook's write can outlive the connection's busy
    // timeout, and `impact` alone used to surface that as `storage_busy` instead of waiting
    // it out.
    let mut out = unwrap_busy(
        with_busy_retry(|| {
            impact_command(&db, &bin, &canon.path, &canon.project_id, &symbol, depth)
                .map_err(CortWrap)
        }),
        |w| w.0,
    )?;
    // Recall is a separate question from cost, so it is opt-in: the default payload stays the small
    // answer the eval priced, and `--coverage` pays for a walk of the indexed files.
    if a.coverage {
        unwrap_busy(
            with_busy_retry(|| {
                coverage::attach(&db, &canon.project_id, Path::new(&canon.path), &mut out)
                    .map_err(CortWrap)
            }),
            |w| w.0,
        )?;
    }
    heal.attach_to(&mut out);
    fill_stale(usage, &out);
    usage.args_summary = heal.summarize(usage::args_summary(Some(&symbol), None, None, None));
    Ok(Emit {
        render_command: Some("impact"),
        format,
        payload: out,
    })
}

fn cmd_usage(args: &[String], _usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = UsageArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("usage", args, &UsageArgs::command(), e))?;
    let days = usage::parse_usage_days(a.days.as_deref())?;
    let format = resolve_fmt(a.format.as_deref())?;
    let payload = match usage::usage_db_path() {
        Some(path) => usage::query_usage_at(&path, days, usage::now_ms())?,
        None => usage::empty_report(days),
    };
    Ok(Emit {
        render_command: Some("usage"),
        format,
        payload,
    })
}

fn cmd_memory(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = MemoryArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("memory", args, &MemoryArgs::command(), e))?;
    let value = match a.action {
        MemoryAction::Alias { action } => match action {
            AliasAction::Add(args) => serde_json::to_value(
                cort::memory_store::alias_add(&args.root, args.from())
                    .map_err(memory_alias_error)?,
            )
            .unwrap_or(Value::Null),
            AliasAction::List { root } => serde_json::to_value(
                cort::memory_store::alias_list(&root).map_err(memory_alias_error)?,
            )
            .unwrap_or(Value::Null),
            AliasAction::Remove(args) => serde_json::to_value(
                cort::memory_store::alias_remove(&args.root, args.from())
                    .map_err(memory_alias_error)?,
            )
            .unwrap_or(Value::Null),
        },
        MemoryAction::Notes { action } => match action {
            NotesAction::OptIn { root } => cort::memory_store::notes_opt_in(&root, true),
            NotesAction::OptOut { root } => cort::memory_store::notes_opt_in(&root, false),
            NotesAction::Status => cort::memory_store::notes_status(),
            NotesAction::Upload {
                dry_run,
                verbose,
                background,
            } => {
                if background {
                    cort::notes_kick::run_background();
                    Ok(json!({}))
                } else {
                    cort::memory_store::notes_upload(
                        dry_run,
                        verbose,
                        cort::memory_store::notes_lock_wait(),
                    )
                }
            }
            NotesAction::List { root } => {
                return Ok(Emit {
                    render_command: None,
                    format: Format::Json,
                    payload: cort::memory_store::notes_list(&root).map_err(memory_read_error)?,
                })
            }
            NotesAction::Show { note_id } => {
                return Ok(Emit {
                    render_command: None,
                    format: Format::Json,
                    payload: cort::memory_store::notes_show(&note_id).map_err(memory_read_error)?,
                })
            }
        }
        .map_err(memory_error)?,
        MemoryAction::Configure { url, token_stdin } => {
            if !token_stdin {
                return Err(CortError::new(
                    "memory_error",
                    json!({"message":"pass --token-stdin"}),
                ));
            }
            let mut token = String::new();
            std::io::stdin()
                .read_to_string(&mut token)
                .map_err(|e| CortError::new("memory_error", json!({"message":e.to_string()})))?;
            let path = cort::memory_store::configure(&url, &token).map_err(memory_error)?;
            json!({"status":"configured","path":path})
        }
        MemoryAction::ImportConfig { from } => {
            let path = cort::memory_store::import_config(&from).map_err(memory_error)?;
            json!({"status":"configured","path":path})
        }
        MemoryAction::Record {
            root,
            key,
            claim,
            waiting_until,
            source,
            line,
            supersedes,
            replace,
            scope,
            tag,
            lean,
        } => {
            // The waiting date's shape is answerable from the arguments alone (#29).
            cort::memory_store::check_waiting_until(waiting_until.as_deref())
                .map_err(memory_ledger_error)?;
            let scope = record_scope(&scope);
            let global = scope == cort::memory_store::RecordScope::Global;
            if global {
                // §11: the existing record row gains `scope: "global"`; absent for project.
                usage.args_summary = json!({"v": 1, "scope": "global"}).to_string();
                usage.project_id = Some(cort::memory_store::global_project().to_string());
            }
            let payload = if tag.is_empty() {
                // Byte-identical to before 2b: no switch check, no tags, no `tags_set`.
                cort::memory::entry_view(
                    &cort::memory_store::record_optional_scoped(
                        &root,
                        &key,
                        &claim,
                        source.as_deref().zip(line),
                        &supersedes,
                        replace,
                        scope,
                        waiting_until,
                    )
                    .map_err(memory_ledger_error)?,
                )
            } else {
                // 2b §3.1/§3.3/§7: today's record JSON plus `tags_set` (the names written);
                // the usage row gains the count only. A partial commit names the landed
                // names in its detail — the count that actually landed reaches the row.
                let result = cort::memory_store::record_tagged_optional_scoped(
                    &root,
                    &key,
                    &claim,
                    source.as_deref().zip(line),
                    &supersedes,
                    replace,
                    scope,
                    &tag,
                    waiting_until,
                );
                let recorded = match result {
                    Ok(recorded) => recorded,
                    Err(error) => {
                        let mut row = usage
                            .args_summary
                            .parse::<serde_json::Value>()
                            .unwrap_or_else(|_| json!({"v": 1}));
                        if global {
                            row["scope"] = json!("global");
                        }
                        if let cort::memory_store::LedgerError::Refused {
                            code: "memory_tag_not_recorded",
                            detail,
                            ..
                        } = &error
                        {
                            row["tags_set"] =
                                json!(detail["tags_written"].as_array().map_or(0, Vec::len));
                        }
                        usage.args_summary = row.to_string();
                        return Err(memory_ledger_error(error));
                    }
                };
                let mut row = usage
                    .args_summary
                    .parse::<serde_json::Value>()
                    .unwrap_or_else(|_| json!({"v": 1}));
                if global {
                    row["scope"] = json!("global");
                }
                row["tags_set"] = json!(recorded.tags_set.len());
                usage.args_summary = row.to_string();
                let mut payload = cort::memory::entry_view(&recorded.entry);
                payload["tags_set"] = json!(recorded.tags_set);
                payload
            };
            if lean.on() {
                return Ok(record_lean("recorded", &payload));
            }
            payload
        }
        MemoryAction::Resolve {
            root,
            key,
            claim,
            source,
            line,
            supersedes,
            scope,
            lean,
        } => {
            let scope = record_scope(&scope);
            if scope == cort::memory_store::RecordScope::Global {
                usage.args_summary = json!({"v": 1, "scope": "global"}).to_string();
                usage.project_id = Some(cort::memory_store::global_project().to_string());
            }
            let payload = cort::memory::entry_view(
                &cort::memory_store::resolve_optional_scoped(
                    &root,
                    &key,
                    &claim,
                    source.as_deref().zip(line),
                    &supersedes,
                    scope,
                )
                .map_err(memory_ledger_error)?,
            );
            if lean.on() {
                return Ok(record_lean("resolved", &payload));
            }
            payload
        }
        MemoryAction::Globalize {
            id,
            claim,
            root,
            lean,
        } => {
            // §11: the globalize row names the global namespace this write lands in and the
            // outcome; no claim text, no ids beyond that.
            usage.args_summary =
                json!({"v": 1, "verb": "globalize", "outcome": "globalized", "scope": "global"})
                    .to_string();
            usage.project_id = Some(cort::memory_store::global_project().to_string());
            let payload = cort::memory_store::globalize(&root, &id, claim.as_deref())
                .map_err(memory_ledger_error)?
                .to_json();
            if lean.on() {
                return Ok(Emit {
                    render_command: Some("memory-list-lean"),
                    format: Format::Lean,
                    payload: json!({"lean": cort::memory_store::render_globalize_lean(&payload)}),
                });
            }
            payload
        }
        MemoryAction::Recall {
            query,
            root,
            harness,
            json: _,
            all,
            also,
            tag,
            keys,
            lean,
        } => {
            usage.project_id = Some(cort::memory_store::project(&root).map_err(memory_error)?);
            // The new flags appear only when given, so a single-query row is unchanged.
            let mut row = json!({"v":1,"harness_declared":harness});
            if !also.is_empty() {
                row["also"] = json!(also.len());
            }
            // §7: the count of `--tag` flags only — never a name or a value.
            if !tag.is_empty() {
                row["tag_filters"] = json!(tag.len());
            }
            if keys {
                row["keys"] = json!(true);
            }
            if lean.on() {
                row["lean"] = json!(true);
            }
            usage.args_summary = row.to_string();
            let ledger = cort::memory_store::Ledger::open().map_err(memory_read_error)?;
            let counted = cort::memory_store::recall_report_counted_with(
                &root,
                &cort::memory_store::RecallRequest {
                    query: &query,
                    also: &also,
                    keys,
                    include_hidden: all,
                    tags: &tag,
                },
                &ledger,
            )
            .map_err(memory_read_error)?;
            let mut report = counted.value;
            // §11: the writer's counts and the merge counts reach the usage row only —
            // counts, never ids or text, and only when nonzero so a no-global, no-write
            // recall's row is byte-identical to before. No emission code lives here.
            if counted.hits_written.written > 0 || counted.hits_written.failed > 0 {
                row["use_hits_written"] = json!(counted.hits_written.written);
                row["use_hits_failed"] = json!(counted.hits_written.failed);
            }
            if counted.global_hits > 0 {
                row["global_hits"] = json!(counted.global_hits);
            }
            if counted.global_omitted > 0 {
                row["global_omitted"] = json!(counted.global_omitted);
            }
            usage.args_summary = row.to_string();
            if lean.on() {
                // Stdout stays hit lines, status lines and `next`; the disclosure goes to stderr.
                if let Some(line) = cort::memory_store::lifecycle_unreadable_line(&report) {
                    eprintln!("{line}");
                }
                return Ok(Emit {
                    render_command: Some(if keys {
                        "memory-keys-lean"
                    } else {
                        "memory-recall-lean"
                    }),
                    format: Format::Lean,
                    payload: report,
                });
            }
            report["harness_declared"] = json!(harness);
            report["remote"] = json!("ok");
            report["machine"] = json!({
                "id": cort::usage::machine_id(),
                "source": cort::usage::machine_id_source(),
            });
            report
        }
        MemoryAction::Status { root, json: _ } => {
            serde_json::to_value(cort::memory_store::status(&root).map_err(memory_read_error)?)
                .unwrap_or(Value::Null)
        }
        MemoryAction::List { root, epoch, lean } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| memory_error(format!("clock error: {e}")))?
                .as_nanos();
            let now = i128::try_from(now).map_err(|_| memory_error("clock overflow".into()))?;
            // A bad --epoch is refused here, before any network use.
            let epoch = match epoch {
                Some(raw) => {
                    let ns = cort::memory_tiers::parse_epoch(&raw).map_err(memory_error)?;
                    Some((raw, ns))
                }
                None => None,
            };
            let project = cort::memory_store::project(&root).map_err(memory_error)?;
            usage.project_id = Some(project);
            let ledger = cort::memory_store::Ledger::open().map_err(memory_read_error)?;
            let report = cort::memory_store::list_report_with(&root, &ledger, epoch, now)
                .map_err(memory_read_error)?;
            if lean.on() {
                return Ok(Emit {
                    render_command: Some("memory-list-lean"),
                    format: Format::Lean,
                    payload: json!({"lean": report.lean()}),
                });
            }
            report.to_json()
        }
        MemoryAction::Check { root } => {
            cort::memory_store::check(&root).map_err(memory_read_error)?
        }
        MemoryAction::Promote {
            id,
            parent_target,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            // Without --parent this is the 1a promote byte for byte; with it, the
            // sequenced promote-then-parent of 2b §3.1.
            let result = match &parent_target {
                Some(parent) => cort::lifecycle_store::promote_parent_scoped(
                    &root,
                    &id,
                    parent,
                    note,
                    harness.clone(),
                    binding,
                ),
                None => cort::lifecycle_store::act_scoped(
                    &root,
                    cort::lifecycle_store::Verb::Promote,
                    &id,
                    cort::lifecycle_store::Release::default(),
                    note,
                    harness.clone(),
                    binding,
                ),
            };
            return lifecycle_emit(
                usage,
                "promote",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                result,
            );
        }
        MemoryAction::Restore {
            id,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "restore",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::act_scoped(
                    &root,
                    cort::lifecycle_store::Verb::Restore,
                    &id,
                    cort::lifecycle_store::Release::default(),
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::Archive {
            id,
            superseded_by,
            quote,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "archive",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::act_scoped(
                    &root,
                    cort::lifecycle_store::Verb::Archive,
                    &id,
                    cort::lifecycle_store::Release {
                        superseded_by,
                        quote,
                    },
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::Drop {
            id,
            superseded_by,
            quote,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "drop",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::act_scoped(
                    &root,
                    cort::lifecycle_store::Verb::Drop,
                    &id,
                    cort::lifecycle_store::Release {
                        superseded_by,
                        quote,
                    },
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::MarkWrong {
            id,
            superseded_by,
            quote,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "mark-wrong",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::act_scoped(
                    &root,
                    cort::lifecycle_store::Verb::Wrong,
                    &id,
                    cort::lifecycle_store::Release {
                        superseded_by,
                        quote,
                    },
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::Use {
            id,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "use",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::use_entry(&root, &id, binding),
            );
        }
        MemoryAction::Parent {
            id,
            parent_id,
            none,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            // The required parent_target group admits exactly one of an id or --none;
            // --none is the clear (`None` in the library), an id is the set.
            let parent = if none { None } else { parent_id.as_deref() };
            return lifecycle_emit(
                usage,
                "parent",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::set_parent_scoped(
                    &root,
                    &id,
                    parent,
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::Tag {
            id,
            sets,
            removes,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "tag",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::tag_scoped(
                    &root,
                    &id,
                    &sets,
                    &removes,
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::Lifecycle {
            state,
            note,
            root,
            project,
            scope,
            harness,
            lean,
        } => {
            let binding = lifecycle_scope(&project, &scope);
            let bound = binding.project_id();
            return lifecycle_emit(
                usage,
                "lifecycle",
                &root,
                &harness,
                lean.on(),
                bound,
                scope.is_some(),
                cort::lifecycle_store::switch_scoped(
                    &root,
                    state == "on",
                    note,
                    harness.clone(),
                    binding,
                ),
            );
        }
        MemoryAction::Review {
            root,
            all,
            scope,
            lean,
        } => {
            let review_scope = if scope.is_some() {
                cort::lifecycle_store::ReviewScope::Global
            } else {
                cort::lifecycle_store::ReviewScope::Caller
            };
            usage.args_summary = json!({"v":1,"verb":"review"}).to_string();
            usage.project_id = cort::memory_store::project(&root).ok();
            let report = cort::lifecycle_store::review_scoped(&root, all, review_scope)
                .map_err(|e| lifecycle_error("review", e))?;
            // #20 §11 + 2c §9: the review usage row gains the global due count when the global
            // namespace contributed (and the filter, when it was named), plus whole-system
            // `candidates`, `components` and `use_rows_read` — counts only, never text.
            {
                let mut row = json!({"v":1,"verb":"review"});
                if let Some(n) = report["globals_due"].as_u64() {
                    row["globals_due"] = json!(n);
                }
                for field in ["candidates", "components", "use_rows_read"] {
                    if let Some(n) = report[field].as_u64() {
                        row[field] = json!(n);
                    }
                }
                if scope.is_some() {
                    row["scope"] = json!("global");
                }
                usage.args_summary = row.to_string();
            }
            if lean.on() {
                return Ok(Emit {
                    render_command: Some("memory-list-lean"),
                    format: Format::Lean,
                    payload: json!({"lean": cort::lifecycle_store::render_review_lean(&report)}),
                });
            }
            report
        }
    };
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload: value,
    })
}

/// `record`/`resolve` under `-f lean`: the one line instead of the entry.
fn record_lean(verb: &str, payload: &Value) -> Emit {
    Emit {
        render_command: Some("memory-list-lean"),
        format: Format::Lean,
        payload: json!({"lean": cort::memory_store::render_record_lean(verb, payload)}),
    }
}

/// The `--scope` of `record`/`resolve` (#20 §2): clap's `value_parser` admits only these two
/// spellings, so anything else is refused before this point.
fn record_scope(scope: &str) -> cort::memory_store::RecordScope {
    if scope == "global" {
        cort::memory_store::RecordScope::Global
    } else {
        cort::memory_store::RecordScope::Project
    }
}

/// The `--project <stored-id>` / `--scope global` binding of a lifecycle verb (2c §6.5).
fn lifecycle_scope(
    project: &Option<String>,
    scope: &Option<String>,
) -> cort::lifecycle_store::Scope {
    cort::lifecycle_store::Scope {
        project: project.clone(),
        global: scope.is_some(),
    }
}

/// The answer of a lifecycle verb. The usage row names the verb and the declared harness only:
/// ids, notes and quotes are the user's words and never enter usage.db. `bound_project` is the
/// namespace the verb bound explicitly (`--project`/`--scope global`), when it named one
/// validly; otherwise the row keeps naming the caller's project.
#[allow(clippy::too_many_arguments)]
fn lifecycle_emit(
    usage: &mut UsageEvent,
    verb: &'static str,
    root: &Path,
    harness: &Option<String>,
    lean: bool,
    bound_project: Option<String>,
    scope_global: bool,
    result: Result<Value, cort::memory_store::LedgerError>,
) -> Result<Emit, CortError> {
    let mut row = json!({"v": 1, "verb": verb});
    if let Some(h) = harness {
        row["harness_declared"] = json!(h);
    }
    // #20 §11: a `--scope global` lifecycle/mark-wrong row names its scope; absent otherwise.
    if scope_global {
        row["scope"] = json!("global");
    }
    usage.args_summary = row.to_string();
    usage.project_id = bound_project.or_else(|| cort::memory_store::project(root).ok());
    let payload = result.map_err(|e| lifecycle_error(verb, e))?;
    // 2c §9: the `use` row carries its outcome, and `already` when today's row already stood.
    // Counts only — the entry id never enters the row, as on every verb here.
    if verb == "use" {
        row["outcome"] = json!("used");
        if payload["already"] == true {
            row["already"] = json!(true);
        }
        usage.args_summary = row.to_string();
    }
    // 2c §9: the mark-wrong row carries its outcome (`marked_wrong`, or `unchanged` when the
    // entry already stood wrong) so the measure forgetting section can count landings apart
    // from refusals. The quote never enters the row, as on every verb here.
    if verb == "mark-wrong" {
        row["outcome"] = payload["outcome"].clone();
        usage.args_summary = row.to_string();
    }
    // 2b §7: the parent row carries its outcome; the tag row its outcome and the counts
    // actually changed (an `unchanged` call reports 0/0). Counts only, never names.
    if verb == "parent" {
        row["outcome"] = payload["outcome"].clone();
        usage.args_summary = row.to_string();
    }
    if verb == "tag" {
        row["outcome"] = payload["outcome"].clone();
        row["tags_set"] = payload["tags_set"].clone();
        row["tags_removed"] = payload["tags_removed"].clone();
        usage.args_summary = row.to_string();
    }
    if lean {
        return Ok(Emit {
            render_command: Some("memory-list-lean"),
            format: Format::Lean,
            payload: json!({"lean": cort::lifecycle_store::render_lean(verb, &payload)}),
        });
    }
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload,
    })
}

/// Write failures keep the memory vocabulary (the code word at the start of a refusal) but name
/// `cort memory recall --all` as the way to settle an unknown outcome.
fn lifecycle_error(verb: &str, error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        // For the entry verbs `key` carries the entry id the event acts on; the switch has none.
        LedgerError::OutcomeUnknown { id, key, kind } => {
            let next = match (verb, key.as_deref()) {
                ("lifecycle", _) => "re-running `cort memory lifecycle on|off` is safe: it answers `unchanged` if the first attempt landed".to_string(),
                (_, Some(entry)) => format!("run `cort memory recall --all \"<topic>\"` to see the state of entry {entry} before re-running"),
                (_, None) => "run `cort memory recall --all \"<topic>\"` to see the entry's state before re-running".to_string(),
            };
            CortError::new(
                "memory_outcome_unknown",
                json!({"id":id,"entry":key,"kind":kind.as_str(),
                    "message":format!("outcome unknown: {}; lifecycle event {id} may or may not have been written; {next}",kind.as_str())}),
            )
        }
        other => memory_ledger_error(other),
    }
}

/// `K=text`, split at the first `=`, the key trimmed; an empty key or text is refused before
/// any network.
fn parse_question_option(raw: &str) -> Result<cort::question::QuestionOption, CortError> {
    match raw.split_once('=') {
        Some((key, text)) if !key.trim().is_empty() && !text.trim().is_empty() => {
            Ok(cort::question::QuestionOption {
                key: key.trim().to_string(),
                text: text.to_string(),
            })
        }
        _ => Err(memory_error(format!(
            "question_option_invalid: --option needs <K>=<text> with neither empty, got {raw:?}"
        ))),
    }
}

/// Write failures keep the memory vocabulary (`remote: <kind>`, the code word at the start of a
/// refusal) but name `cort question list` as the way to settle an unknown outcome.
fn question_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { id, kind, .. } => CortError::new(
            "memory_outcome_unknown",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; question event {id} may or may not have been written; run `cort question list --all` before re-running",kind.as_str())}),
        ),
        other => memory_ledger_error(other),
    }
}

/// Write failures keep the memory vocabulary (`remote: <kind>`, the code word at the start of a
/// refusal) but name `cort handoff list` as the way to settle an unknown outcome.
fn handoff_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { id, kind, .. } => CortError::new(
            "memory_outcome_unknown",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; handoff event {id} may or may not have been written; run `cort handoff list --all` before re-running",kind.as_str())}),
        ),
        other => memory_ledger_error(other),
    }
}

/// Write failures keep the memory vocabulary (`remote: <kind>`, the code word at the start of a
/// refusal) but name `cort remind list` as the way to settle an unknown outcome.
fn remind_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { id, kind, .. } => CortError::new(
            "memory_outcome_unknown",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; reminder event {id} may or may not have been written; run `cort remind list --all` before re-running",kind.as_str())}),
        ),
        other => memory_ledger_error(other),
    }
}

fn cmd_remind(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    use cort::remind_store::{self, AddArgs, CloseReason, ListFilter};
    let a = RemindArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("remind", args, &RemindArgs::command(), e))?;
    // The row names the verb and the declared harness only: reminder text, notes, ids,
    // dates and search terms are the user's words and never enter usage.db.
    // The verb `show` is its own usage verb (issue #14: an alias of `list <id>` in
    // output, `show` in the row); `note rm` rows as `note-rm`. A dry run is tagged
    // `dry_run: true` either way: the row is still recorded, nothing is written.
    let (verb, harness, root, format, dry_run) = match &a.action {
        RemindAction::Add {
            harness,
            root,
            format,
            dry_run,
            ..
        } => ("add", harness, root, format, *dry_run),
        RemindAction::List { root, format, .. } => ("list", &None, root, format, false),
        RemindAction::Show { root, format, .. } => ("show", &None, root, format, false),
        RemindAction::Defer {
            harness,
            root,
            format,
            dry_run,
            ..
        } => ("defer", harness, root, format, *dry_run),
        RemindAction::Close {
            harness,
            root,
            format,
            dry_run,
            ..
        } => ("close", harness, root, format, *dry_run),
        RemindAction::Edit {
            harness,
            root,
            format,
            dry_run,
            ..
        } => ("edit", harness, root, format, *dry_run),
        RemindAction::Wake {
            harness,
            root,
            format,
            dry_run,
            ..
        } => ("wake", harness, root, format, *dry_run),
        RemindAction::Note { action } => match action {
            NoteAction::Rm {
                harness,
                root,
                format,
                dry_run,
                ..
            } => ("note-rm", harness, root, format, *dry_run),
        },
    };
    let mut row = json!({"v": 1, "verb": verb});
    if let Some(h) = harness {
        row["harness_declared"] = json!(h);
    }
    if dry_run {
        row["dry_run"] = json!(true);
    }
    usage.args_summary = row.to_string();
    usage.project_id = cort::memory_store::project(root).ok();
    let format = resolve_fmt(format.as_deref())?;
    let (render_command, payload) = match a.action {
        RemindAction::Add {
            text,
            on,
            lead,
            blocks,
            force,
            supersedes,
            wake,
            dry_run,
            harness,
            root,
            format: _,
        } => {
            // Bounds and the date parse need no network, so they are refused here, before
            // the store opens the ledger: an unconfigured machine answers them as itself.
            cort::remind::validate_add(&text, blocks.as_deref(), lead)
                .map_err(remind_validation_error)?;
            cort::remind::parse_on(&on).map_err(memory_error)?;
            if let Some(wake) = &wake {
                cort::remind::validate_wake(wake).map_err(memory_error)?;
            }
            let args = AddArgs {
                text,
                on,
                lead,
                blocks,
                harness,
                force,
                supersedes,
                wake,
                dry_run,
            };
            (
                "remind-add",
                remind_store::add(&root, args).map_err(remind_error)?,
            )
        }
        RemindAction::List {
            id,
            open: _,
            closed,
            all,
            terms,
            root,
            format: _,
        } => {
            let filter = if all {
                ListFilter::All
            } else if closed {
                ListFilter::Closed
            } else {
                ListFilter::Open
            };
            let matching = (!terms.is_empty()).then(|| terms.join(" "));
            (
                "remind-list",
                remind_store::list(&root, filter, id.as_deref(), matching.as_deref())
                    .map_err(memory_read_error)?,
            )
        }
        RemindAction::Show {
            id,
            root,
            format: _,
        } => (
            "remind-show",
            remind_store::list(&root, ListFilter::Open, Some(&id), None)
                .map_err(memory_read_error)?,
        ),
        RemindAction::Defer {
            id,
            on,
            note,
            dry_run,
            harness,
            root,
            format: _,
        } => {
            // As with add: a malformed --on is refused before the ledger is opened.
            cort::remind::parse_on(&on).map_err(memory_error)?;
            if let Some(note) = note.as_deref() {
                cort::remind::validate_note(note).map_err(remind_validation_error)?;
            }
            (
                "remind-defer",
                remind_store::defer(&root, &id, &on, note, harness, dry_run)
                    .map_err(remind_error)?,
            )
        }
        RemindAction::Close {
            id,
            reason,
            of,
            by,
            note,
            memory,
            dry_run,
            harness,
            root,
            format: _,
        } => {
            // The pairing rules need no network: clap itself refuses the missing direction
            // (`required_if_eq` on --of/--by); the extra direction is refused through clap's
            // own error machinery (`pairing_fail`), and the store re-checks both for library
            // callers.
            if reason != "duplicate" && of.is_some() {
                return Err(pairing_fail(args, "--of", "duplicate"));
            }
            if reason != "superseded" && by.is_some() {
                return Err(pairing_fail(args, "--by", "superseded"));
            }
            if reason != "done" && memory.is_some() {
                return Err(pairing_fail(args, "--memory", "done"));
            }
            // #29: a done close without its result is refused before the ledger opens,
            // exactly as the pairing rules above; the store re-checks for library callers.
            if reason == "done" && note.as_deref().is_none_or(|n| n.trim().is_empty()) {
                return Err(CortError::new(
                    "remind_note_required",
                    json!({"message": "remind_note_required: --reason done needs --note \"<result>\""}),
                ));
            }
            if let Some(note) = note.as_deref() {
                cort::remind::validate_note(note).map_err(remind_validation_error)?;
            }
            let reason = match reason.as_str() {
                "done" => CloseReason::Done,
                "moot" => CloseReason::Moot,
                "superseded" => CloseReason::Superseded,
                _ => CloseReason::Duplicate,
            };
            (
                "remind-close",
                remind_store::close(&root, &id, reason, of, by, note, harness, dry_run, memory)
                    .map_err(remind_error)?,
            )
        }
        RemindAction::Edit {
            id,
            text,
            note,
            dry_run,
            harness,
            root,
            format: _,
        } => {
            // The text and note bounds need no network, as add's do.
            cort::remind::validate_text(&text).map_err(remind_validation_error)?;
            if let Some(note) = note.as_deref() {
                cort::remind::validate_note(note).map_err(remind_validation_error)?;
            }
            (
                "remind-edit",
                remind_store::edit(&root, &id, &text, note, harness, dry_run)
                    .map_err(remind_error)?,
            )
        }
        RemindAction::Wake {
            id,
            to,
            none: _,
            dry_run,
            harness,
            root,
            format: _,
        } => {
            if let Some(to) = &to {
                cort::remind::validate_wake(to).map_err(memory_error)?;
            }
            (
                "remind-wake",
                remind_store::wake(&root, &id, to.as_deref(), harness, dry_run)
                    .map_err(remind_error)?,
            )
        }
        RemindAction::Note { action } => match action {
            NoteAction::Rm {
                id,
                n,
                dry_run,
                harness,
                root,
                format: _,
            } => (
                "remind-note-rm",
                remind_store::note_rm(&root, &id, n, harness, dry_run).map_err(remind_error)?,
            ),
        },
    };
    Ok(Emit {
        render_command: Some(render_command),
        format,
        payload,
    })
}

/// Write and read failures keep the memory vocabulary but name `cort role who` as the way to
/// settle an outcome. A `Refused` (role_held, role_not_permitted, role_not_held) keeps its own
/// code and detail.
fn role_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "role_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { id, kind, .. } => CortError::new(
            "role_outcome_unknown",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; role event {id} may or may not have been written; run `cort role who` before re-running",kind.as_str())}),
        ),
        LedgerError::CommittedUnverified { id, kind, detail } => CortError::new(
            "role_committed_unverified",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("committed_unverified: {}{}; {id} was written but the re-read failed; run `cort role who` when the database is readable",kind.as_str(),detail.map(|d| format!(" ({d})")).unwrap_or_default())}),
        ),
        other => memory_ledger_error(other),
    }
}

fn cmd_role(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    use cort::role_store::{self, Identity};
    let a = RoleArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("role", args, &RoleArgs::command(), e))?;
    // The row names the verb and the declared harness only: role text, quotes, session ids,
    // hosts and accounts are the caller's words and never enter usage.db.
    let (verb, harness, root, format) = match &a.action {
        RoleAction::Define {
            harness,
            root,
            format,
            ..
        } => ("define", harness, root, format),
        RoleAction::Show { root, format, .. } => ("show", &None, root, format),
        RoleAction::Assign {
            harness,
            root,
            format,
            ..
        } => ("assign", harness, root, format),
        RoleAction::Unassign {
            harness,
            root,
            format,
            ..
        } => ("unassign", harness, root, format),
        RoleAction::Undefine {
            harness,
            root,
            format,
            ..
        } => ("undefine", harness, root, format),
        RoleAction::Claim {
            harness,
            root,
            format,
            ..
        } => ("claim", harness, root, format),
        RoleAction::Release {
            harness,
            root,
            format,
            ..
        } => ("release", harness, root, format),
        RoleAction::Renew {
            harness,
            root,
            format,
            ..
        } => ("renew", harness, root, format),
        RoleAction::Who { root, format } => ("who", &None, root, format),
    };
    let mut row = json!({"v": 1, "verb": verb});
    if let Some(h) = harness {
        row["harness_declared"] = json!(h);
    }
    usage.args_summary = row.to_string();
    usage.project_id = cort::memory_store::project(root).ok();
    let format = resolve_fmt(format.as_deref())?;
    let (render_command, payload) = match a.action {
        RoleAction::Define {
            role,
            duties,
            keeps,
            may,
            must_not,
            answers_to,
            if_coordinator_absent,
            deputy,
            model,
            account,
            host_kind,
            stale_after,
            priority,
            quote,
            as_human,
            harness,
            root,
            format: _,
        } => {
            // Bounds and the role-name rule need no network, so they are refused here, before
            // the store opens the ledger: an unconfigured machine answers them as itself.
            let args = cort::role::DefineArgs {
                role,
                duties,
                keeps,
                may,
                must_not,
                answers_to,
                if_coordinator_absent,
                deputy,
                model,
                account,
                host_kind,
                stale_after,
                priority,
                quote,
                as_human,
            };
            cort::role::validate_define(&args).map_err(memory_error)?;
            (
                "role-define",
                role_store::define(&root, args, harness).map_err(role_error)?,
            )
        }
        RoleAction::Show {
            role,
            root,
            format: _,
        } => {
            if let Some(name) = &role {
                cort::role::check_role_name(name).map_err(memory_error)?;
            }
            (
                "role-show",
                role_store::show(&root, role.as_deref()).map_err(memory_read_error)?,
            )
        }
        RoleAction::Assign {
            role,
            host,
            session,
            as_human,
            harness,
            root,
            format: _,
        } => {
            cort::role::check_role_name(&role).map_err(memory_error)?;
            cort::role::validate_host(&host).map_err(memory_error)?;
            let identity = Identity::new(session.as_deref(), None, None).map_err(role_error)?;
            (
                "role-assign",
                role_store::assign(&root, &role, &host, &identity, as_human.as_deref(), harness)
                    .map_err(role_error)?,
            )
        }
        RoleAction::Unassign {
            role,
            host,
            session,
            as_human,
            harness,
            root,
            format: _,
        } => {
            cort::role::check_role_name(&role).map_err(memory_error)?;
            cort::role::validate_host(&host).map_err(memory_error)?;
            let identity = Identity::new(session.as_deref(), None, None).map_err(role_error)?;
            (
                "role-unassign",
                role_store::unassign(&root, &role, &host, &identity, as_human.as_deref(), harness)
                    .map_err(role_error)?,
            )
        }
        RoleAction::Undefine {
            role,
            session,
            as_human,
            harness,
            root,
            format: _,
        } => {
            cort::role::check_role_name(&role).map_err(memory_error)?;
            let identity = Identity::new(session.as_deref(), None, None).map_err(role_error)?;
            (
                "role-undefine",
                role_store::undefine(&root, &role, &identity, as_human.as_deref(), harness)
                    .map_err(role_error)?,
            )
        }
        RoleAction::Claim {
            role,
            session,
            model,
            account,
            as_human,
            harness,
            root,
            format: _,
        } => {
            cort::role::check_role_name(&role).map_err(memory_error)?;
            let identity = Identity::new(session.as_deref(), model.as_deref(), account.as_deref())
                .map_err(role_error)?;
            (
                "role-claim",
                role_store::claim(&root, &role, &identity, as_human.as_deref(), harness)
                    .map_err(role_error)?,
            )
        }
        RoleAction::Release {
            role,
            session,
            holder,
            why,
            as_human,
            harness,
            root,
            format: _,
        } => {
            cort::role::check_role_name(&role).map_err(memory_error)?;
            if let Some(why) = &why {
                cort::role::validate_why(why).map_err(memory_error)?;
            }
            let identity = Identity::new(session.as_deref(), None, None).map_err(role_error)?;
            (
                "role-release",
                role_store::release(
                    &root,
                    &role,
                    &identity,
                    holder.as_deref(),
                    why,
                    as_human.as_deref(),
                    harness,
                )
                .map_err(role_error)?,
            )
        }
        RoleAction::Renew {
            session,
            model,
            account,
            background,
            harness,
            root,
            format: _,
        } => {
            let result = Identity::new(session.as_deref(), model.as_deref(), account.as_deref())
                .and_then(|identity| {
                    let ledger = cort::afk_store::open_ledger()?;
                    let renewed = role_store::renew_with(&root, &identity, harness, &ledger)?;
                    // The renew names every role this session still holds: the local record the
                    // prompt hook reads for the coordinator's ask (afk §4).
                    if let Ok(project) = cort::memory_store::project(&root) {
                        let coordinates = renewed["roles"].as_array().is_some_and(|roles| {
                            roles.iter().any(|r| r == cort::role::COORDINATOR)
                        });
                        cort::afk_local::record_coordinator(
                            &cort::data_dir::data_dir(),
                            &project,
                            &identity.session,
                            coordinates,
                        );
                    }
                    Ok(renewed)
                });
            if background {
                // The kick also refreshes the local AFK snapshot (§4): one extra read of the
                // presence table, so a session started before `afk on` learns of it within one
                // renew interval. A failed read writes nothing and stays silent, like every
                // other failure on this path.
                let as_of_ns = cort::afk_snapshot::now_ns();
                if let Ok(status) = cort::afk_store::status() {
                    cort::afk_snapshot::persist(&status, as_of_ns);
                }
                // `--background` is kicked from a hook: it prints nothing and exits 0 on every
                // path, so a failure becomes a payload, never an error exit.
                let payload = result
                    .map_err(role_error)
                    .unwrap_or_else(|e| json!({"outcome": "error", "error": e.code}));
                ("role-renew", payload)
            } else {
                ("role-renew", result.map_err(role_error)?)
            }
        }
        RoleAction::Who { root, format: _ } => (
            "role-who",
            role_store::who(&root).map_err(memory_read_error)?,
        ),
    };
    Ok(Emit {
        render_command: Some(render_command),
        format,
        payload,
    })
}

/// `--item` plus one parallel list applied by index. A list given at all has exactly one entry
/// per `--item` (like `--status`): an empty entry means that item gets nothing -- the way to
/// skip an index without shifting the rest -- and a list not given gives every item nothing.
fn zipped(name: &str, list: &[String], items: usize) -> Result<Vec<Option<String>>, String> {
    if !list.is_empty() && list.len() != items {
        return Err(format!(
            "handoff_list_length: --{name} has {} entries for {items} --item values (a list needs one entry per --item; an empty entry skips an item)",
            list.len()
        ));
    }
    Ok((0..items)
        .map(|index| {
            list.get(index)
                .filter(|value| !value.trim().is_empty())
                .cloned()
        })
        .collect())
}

/// `cort snap`'s `--item` list with `--probe`/`--until` zipped on by index.
fn snap_items(
    items: &[String],
    probe: &[String],
    until: &[String],
) -> Result<Vec<cort::handoff::HandoffItem>, String> {
    let probe = zipped("probe", probe, items.len())?;
    let until = zipped("until", until, items.len())?;
    Ok(items
        .iter()
        .enumerate()
        .map(|(index, text)| cort::handoff::HandoffItem {
            text: text.clone(),
            probe: probe[index].clone(),
            until: until[index].clone(),
            status: None,
            why: None,
            origin: None,
        })
        .collect())
}

/// `cort sleep`'s `--item` list: one `--status` per item (a shape the parser alone cannot
/// express), `--probe`, `--until` and `--why` zipped on by index.
fn sleep_items(
    items: &[String],
    status: &[String],
    probe: &[String],
    until: &[String],
    why: &[String],
) -> Result<Vec<cort::handoff::HandoffItem>, String> {
    if status.len() != items.len() {
        return Err(format!(
            "handoff_status_mismatch: --status needs one entry per --item ({} for {})",
            status.len(),
            items.len()
        ));
    }
    let probe = zipped("probe", probe, items.len())?;
    let until = zipped("until", until, items.len())?;
    let why = zipped("why", why, items.len())?;
    Ok(items
        .iter()
        .enumerate()
        .map(|(index, text)| cort::handoff::HandoffItem {
            text: text.clone(),
            probe: probe[index].clone(),
            until: until[index].clone(),
            status: Some(status[index].clone()),
            why: why[index].clone(),
            origin: None,
        })
        .collect())
}

/// The row both write verbs share: verb, item count and the declared harness only -- item
/// text, probes, roles and sessions are the caller's words and never enter usage.db.
fn handoff_row(verb: &str, items: usize, harness: Option<&str>) -> String {
    let mut row = json!({"v": 1, "verb": verb, "items": items});
    if let Some(harness) = harness {
        row["harness_declared"] = json!(harness);
    }
    row.to_string()
}

fn cmd_snap(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = SnapArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("snap", args, &SnapArgs::command(), e))?;
    usage.args_summary = handoff_row("snap", a.item.len(), a.harness.as_deref());
    usage.project_id = cort::memory_store::project(&a.root).ok();
    let format = resolve_fmt(a.format.as_deref())?;
    let session = a
        .session
        .or_else(|| std::env::var("CORT_SESSION").ok())
        .unwrap_or_default();
    // Bounds need no network, so they are refused here, before the store opens the ledger.
    cort::handoff::normalize_identity("session", &session).map_err(memory_error)?;
    if let Some(role) = a.role.as_deref() {
        cort::handoff::normalize_identity("role", role).map_err(memory_error)?;
    }
    let items = snap_items(&a.item, &a.probe, &a.until).map_err(memory_error)?;
    cort::handoff::validate_items(false, &items).map_err(memory_error)?;
    cort::handoff_store::check_until_not_past(&items).map_err(handoff_error)?;
    let place = cort::handoff_store::detect_place();
    let payload = cort::handoff_store::snap_for(
        &a.root,
        a.role.as_deref(),
        &session,
        items,
        a.harness,
        &place,
    )
    .map_err(handoff_error)?;
    Ok(Emit {
        render_command: Some("handoff-snap"),
        format,
        payload,
    })
}

/// `cort zoneout`: parse only -- the bounds, the write cases and the outcome live in
/// [`cort::zoneout`]. The usage row is set before the verb runs (as `snap` sets its item
/// count before validating), so a secret refusal still records its count on the error path.
fn cmd_zoneout(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = ZoneoutArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("zoneout", args, &ZoneoutArgs::command(), e))?;
    usage.args_summary = cort::zoneout::row_fields(0, a.clear, 0, 0).to_string();
    usage.project_id = cort::memory_store::project(&a.root).ok();
    let format = resolve_fmt(a.format.as_deref())?;
    let input = cort::zoneout::Input {
        session: a
            .session
            .or_else(|| std::env::var("CORT_SESSION").ok())
            .unwrap_or_default(),
        doing: a.doing,
        next: a.next,
        promised: a.promised,
        waiting: a.waiting,
        clear: a.clear,
        root: a.root,
    };
    let place = cort::handoff_store::detect_place();
    match cort::zoneout::run(&input, &place) {
        Ok(outcome) => {
            usage.args_summary = cort::zoneout::row_fields(
                outcome.fields_set(),
                outcome.cleared,
                0,
                outcome.db_written,
            )
            .to_string();
            if format == Format::Lean {
                Ok(Emit {
                    render_command: Some("zoneout-lean"),
                    format,
                    payload: json!({"lean": outcome.render_lean()}),
                })
            } else {
                Ok(Emit {
                    render_command: Some("zoneout"),
                    format,
                    payload: outcome.payload(),
                })
            }
        }
        Err(error) => {
            usage.args_summary =
                cort::zoneout::row_fields(error.fields_set, error.cleared, error.refused_secret, 0)
                    .to_string();
            Err(error.to_cort_error())
        }
    }
}

/// `cort zonein`: parse only -- the read, the local-only degradation and the rendering live
/// in [`cort::zonein`]. Read-only (§12.7): exit 0 even when the database is absent or the
/// read fails (the outcome says so); a bad argument is an ordinary error, exit 1.
fn cmd_zonein(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = ZoneinArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("zonein", args, &ZoneinArgs::command(), e))?;
    let mut row = json!({ "v": 1, "verb": "zonein" });
    usage.args_summary = row.to_string();
    usage.project_id = cort::memory_store::project(&a.root).ok();
    let format = resolve_fmt(a.format.as_deref())?;
    let input = cort::zonein::Input {
        session: a.session.or_else(|| std::env::var("CORT_SESSION").ok()),
        root: a.root,
    };
    match cort::zonein::run(&input) {
        Ok(outcome) => {
            if let Some(counts) = outcome.counts.to_value().as_object() {
                for (key, value) in counts {
                    row[key] = value.clone();
                }
                usage.args_summary = row.to_string();
            }
            if format == Format::Lean {
                Ok(Emit {
                    render_command: Some("zonein-lean"),
                    format,
                    payload: json!({"lean": outcome.render_lean()}),
                })
            } else {
                Ok(Emit {
                    render_command: Some("zonein"),
                    format,
                    payload: outcome.payload(),
                })
            }
        }
        Err(message) => Err(CortError::new("zonein_error", json!({"message": message}))),
    }
}

fn cmd_sleep(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = SleepArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("sleep", args, &SleepArgs::command(), e))?;
    usage.args_summary = handoff_row("sleep", a.item.len(), a.harness.as_deref());
    usage.project_id = cort::memory_store::project(&a.root).ok();
    let format = resolve_fmt(a.format.as_deref())?;
    let session = a
        .session
        .or_else(|| std::env::var("CORT_SESSION").ok())
        .unwrap_or_default();
    cort::handoff::normalize_identity("session", &session).map_err(memory_error)?;
    if let Some(role) = a.role.as_deref() {
        cort::handoff::normalize_identity("role", role).map_err(memory_error)?;
    }
    let items =
        sleep_items(&a.item, &a.status, &a.probe, &a.until, &a.why).map_err(memory_error)?;
    cort::handoff::validate_items(true, &items).map_err(memory_error)?;
    cort::handoff_store::check_until_not_past(&items).map_err(handoff_error)?;
    let place = cort::handoff_store::detect_place();
    let payload = cort::handoff_store::sleep_for(
        &a.root,
        a.role.as_deref(),
        &session,
        items,
        a.harness,
        &place,
    )
    .map_err(handoff_error)?;
    Ok(Emit {
        render_command: Some("handoff-sleep"),
        format,
        payload,
    })
}

fn cmd_handoff(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = HandoffArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("handoff", args, &HandoffArgs::command(), e))?;
    // As with remind: the row names the verb (and, for the write verbs, the item count) and
    // the declared harness only. Item ids are pointers into the shared database, not content,
    // but `cort handoff list` answers the same question the row would, so only the verb goes in.
    let (verb, harness, root, format) = match &a.action {
        HandoffAction::List { root, format, .. } => ("list", &None, root, format),
        HandoffAction::Adopt {
            harness,
            root,
            format,
            ..
        } => ("adopt", harness, root, format),
        HandoffAction::Drop {
            harness,
            root,
            format,
            ..
        } => ("drop", harness, root, format),
    };
    usage.args_summary = handoff_row(verb, 0, harness.as_deref());
    usage.project_id = cort::memory_store::project(root).ok();
    let format = resolve_fmt(format.as_deref())?;
    let (render_command, payload) = match a.action {
        HandoffAction::List {
            role, all, root, ..
        } => (
            "handoff-list",
            cort::handoff_store::list(&root, role.as_deref(), all).map_err(memory_read_error)?,
        ),
        HandoffAction::Adopt {
            item_id,
            session,
            harness,
            root,
            ..
        } => {
            cort::handoff::normalize_identity("session", &session).map_err(memory_error)?;
            // The id's shape needs no network; ambiguity and existence are the read's.
            cort::handoff::check_item_id(&item_id).map_err(memory_error)?;
            (
                "handoff-adopt",
                cort::handoff_store::adopt(&root, &item_id, &session, harness)
                    .map_err(handoff_error)?,
            )
        }
        HandoffAction::Drop {
            item_id,
            why,
            session,
            harness,
            root,
            ..
        } => {
            if let Some(why) = why.as_deref() {
                cort::handoff::validate_why(why).map_err(memory_error)?;
            }
            if let Some(session) = session.as_deref() {
                cort::handoff::normalize_identity("session", session).map_err(memory_error)?;
            }
            cort::handoff::check_item_id(&item_id).map_err(memory_error)?;
            (
                "handoff-drop",
                cort::handoff_store::drop_item(&root, &item_id, why, session, harness)
                    .map_err(handoff_error)?,
            )
        }
    };
    Ok(Emit {
        render_command: Some(render_command),
        format,
        payload,
    })
}

/// Write failures keep the memory vocabulary but name `cort wake check list` as the way to
/// settle an unknown outcome.
fn wake_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { id, kind, .. } => CortError::new(
            "memory_outcome_unknown",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; wake check event {id} may or may not have been written; run `cort wake check list` before re-running",kind.as_str())}),
        ),
        other => memory_ledger_error(other),
    }
}

fn cmd_wake(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    cmd_wake_with_ledger(args, usage, None)
}

fn cmd_wake_with_ledger(
    args: &[String],
    usage: &mut UsageEvent,
    ledger: Option<&cort::memory_store::Ledger>,
) -> Result<Emit, CortError> {
    use cort::wake_check_store;
    let a = WakeArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("wake", args, &WakeArgs::command(), e))?;
    // The row names the verb and the declared harness only: probe commands, expect
    // patterns, if-missing text and check names are the user's words and never enter
    // usage.db.
    let (verb, harness, root, format) = match &a.action {
        Some(WakeAction::Check {
            action:
                WakeCheckAction::Add {
                    harness,
                    root,
                    format,
                    ..
                },
        }) => ("check-add", harness, root, format),
        Some(WakeAction::Check {
            action:
                WakeCheckAction::Remove {
                    harness,
                    root,
                    format,
                    ..
                },
        }) => ("check-remove", harness, root, format),
        Some(WakeAction::Check {
            action: WakeCheckAction::List { root, format, .. },
        }) => ("check-list", &None, root, format),
        Some(WakeAction::Trust { root, format, .. }) => ("trust", &None, root, format),
        Some(WakeAction::RunChecks { root, format, .. }) => ("run-checks", &None, root, format),
        None => ("brief", &None, &a.root, &a.format),
    };
    let mut row = json!({ "v": 1, "verb": verb });
    if let Some(h) = harness {
        row["harness_declared"] = json!(h);
    }
    usage.args_summary = row.to_string();
    usage.project_id = cort::memory_store::project(root).ok();
    let format = resolve_fmt(format.as_deref())?;
    let (render_command, payload) = match a.action {
        None => {
            let session = a.session.or_else(|| std::env::var("CORT_SESSION").ok());
            if let Some(role) = a.role.as_deref() {
                cort::role::check_role_name(role).map_err(memory_error)?;
            }
            if let Some(session) = session.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                cort::role::validate_session(session).map_err(memory_error)?;
            }
            let source = cort::wake::Source::parse(a.source.as_deref());
            let mut cli_wake = match ledger {
                Some(ledger) => {
                    let identity = cort::role_store::Identity::new(session.as_deref(), None, None)
                        .map_err(memory_read_error)?;
                    let trust = cort::probe::Trust::empty();
                    cort::wake::run_cli_with(
                        ledger,
                        &a.root,
                        &identity.session,
                        a.role.as_deref(),
                        a.claim,
                        source,
                        &trust,
                        None,
                        cort::probe::PER_PROBE,
                        cort::probe::TOTAL,
                    )
                }
                None => cort::wake::run_cli(
                    &a.root,
                    session.as_deref(),
                    a.role.as_deref(),
                    a.claim,
                    source,
                ),
            }
            .map_err(role_error)?;
            set_shown_ask(cli_wake.result.ask.take());
            if let Some(fields) = cort::wake::row_fields(&cli_wake.result).as_object() {
                for (key, value) in fields {
                    row[key] = value.clone();
                }
                usage.args_summary = row.to_string();
            }
            ("wake-brief", cli_wake.json)
        }
        Some(WakeAction::Check {
            action:
                WakeCheckAction::Add {
                    name,
                    probe,
                    expect,
                    if_missing,
                    role,
                    harness,
                    root,
                    format: _,
                },
        }) => {
            // Bounds and the expect regex need no network, so they are refused here, before
            // the store opens the ledger: an unconfigured machine answers them as itself.
            cort::wake_check::validate_add(
                &name,
                &probe,
                expect.as_deref(),
                if_missing.as_deref(),
                role.as_deref(),
            )
            .map_err(memory_error)?;
            let args = wake_check_store::AddArgs {
                name,
                probe,
                expect,
                if_missing,
                role,
                harness,
            };
            (
                "wake-check-add",
                match ledger {
                    Some(ledger) => wake_check_store::add_with(&root, args, ledger),
                    None => wake_check_store::add(&root, args),
                }
                .map_err(wake_error)?,
            )
        }
        Some(WakeAction::Check {
            action:
                WakeCheckAction::Remove {
                    name,
                    harness,
                    root,
                    format: _,
                },
        }) => (
            "wake-check-remove",
            wake_check_store::remove(&root, &name, harness).map_err(wake_error)?,
        ),
        Some(WakeAction::Check {
            action:
                WakeCheckAction::List {
                    role,
                    root,
                    format: _,
                },
        }) => (
            "wake-check-list",
            match ledger {
                Some(ledger) => wake_check_store::list_with(&root, role.as_deref(), ledger),
                None => wake_check_store::list(&root, role.as_deref()),
            }
            .map_err(memory_read_error)?,
        ),
        Some(WakeAction::Trust {
            probe,
            root,
            format: _,
        }) => {
            let prefix = (probe != "all-listed").then_some(probe);
            (
                "wake-trust",
                match ledger {
                    Some(ledger) => wake_check_store::trust_with(&root, prefix.as_deref(), ledger),
                    None => wake_check_store::trust(&root, prefix.as_deref()),
                }
                .map_err(wake_error)?,
            )
        }
        Some(WakeAction::RunChecks {
            role,
            root,
            format: _,
        }) => (
            "wake-run-checks",
            match ledger {
                Some(ledger) => wake_check_store::run_checks_with(&root, role.as_deref(), ledger),
                None => wake_check_store::run_checks(&root, role.as_deref()),
            }
            .map_err(memory_read_error)?,
        ),
    };
    Ok(Emit {
        render_command: Some(render_command),
        format,
        payload,
    })
}

/// Write failures keep the memory vocabulary but name `cort afk status` as the way to
/// settle an unknown outcome. A `Refused` (a `--quote`/`--note` bound) keeps its own code.
fn afk_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was written; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { id, kind, .. } => CortError::new(
            "memory_outcome_unknown",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; presence event {id} may or may not have been written; run `cort afk status` before re-running",kind.as_str())}),
        ),
        other => memory_ledger_error(other),
    }
}

fn afk_refusal(error: cort::afk::Refusal) -> CortError {
    CortError::new(
        error.code,
        json!({"message": error.message, "field": error.field}),
    )
}

/// The shared `--session`/`--prompt-sha256`/`--away-id` validation of the two hook-written
/// children (`maybe-back`, `back-dot`), in their own error codes. Returns the normalised
/// session and the trimmed away id.
fn afk_child_args(
    session: &str,
    prompt_sha256: &str,
    away_id: &str,
) -> Result<(String, String), CortError> {
    let session = cort::handoff::normalize_identity("session", session)
        .map_err(|message| CortError::new("afk_session", json!({ "message": message })))?;
    if prompt_sha256.len() != 64 || !prompt_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CortError::new(
            "afk_prompt_sha256",
            json!({"message": "--prompt-sha256 is the prompt's sha256: 64 hex characters"}),
        ));
    }
    let away_id = away_id.trim();
    if away_id.is_empty()
        || away_id.len() > 64
        || !away_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(CortError::new(
            "afk_away_id",
            json!({"message": "--away-id is the id of the away event the hook saw: non-empty, at most 64 letters, digits, '-' or '_'"}),
        ));
    }
    Ok((session, away_id.to_string()))
}

fn cmd_afk(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = AfkArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("afk", args, &AfkArgs::command(), e))?;
    // The row is set before any validation runs, so a refusal still records it: §6 fields
    // only (v, verb, quoted, until_set, outcome) -- the quote, note, session and harness
    // are the supervisor's words or identity and never enter usage.db. `outcome` starts
    // at `error` and becomes `ok` only on a completed call.
    let (verb, quoted, until_set, format_raw) = match &a.action {
        AfkAction::On {
            quote,
            until,
            format,
            ..
        } => ("on", quote.is_some(), until.is_some(), format.as_deref()),
        AfkAction::Off { quote, format, .. } => ("off", quote.is_some(), false, format.as_deref()),
        AfkAction::Status { format } => ("status", false, false, format.as_deref()),
        AfkAction::MaybeBack { format, .. } => ("maybe-back", false, false, format.as_deref()),
        AfkAction::BackDot { format, .. } => ("back-dot", false, false, format.as_deref()),
    };
    usage.args_summary = cort::afk::row_fields(verb, quoted, until_set, "error").to_string();
    let format = resolve_fmt(format_raw)?;
    // Bounds and the --until parse need no network, so they are refused here, before the
    // store opens the ledger: an unconfigured machine answers them as itself.
    let session_default;
    let mut period_over = false;
    let mut back_dot_wrote = false;
    let before_ns = cort::afk_snapshot::now_ns();
    let status = match a.action {
        AfkAction::On {
            quote,
            until,
            note,
            session,
            harness,
            format: _,
        } => {
            // Missing is `quote_required`; present-but-blank is the field's own refusal
            // from validate_field below.
            let quote_text = quote
                .as_deref()
                .ok_or_else(|| afk_refusal(cort::afk::quote_required()))?;
            cort::afk::validate_field("--quote", quote_text).map_err(afk_refusal)?;
            if let Some(note) = note.as_deref() {
                cort::afk::validate_field("--note", note).map_err(afk_refusal)?;
            }
            let until_ns = until
                .as_deref()
                .map(cort::remind::parse_on)
                .transpose()
                .map_err(memory_error)?
                .map(|due| due.due_at);
            session_default = session
                .or_else(|| std::env::var("CORT_SESSION").ok())
                .unwrap_or_default();
            cort::afk_store::on(
                quote_text,
                until_ns,
                note.as_deref(),
                Some(&session_default),
                harness.as_deref(),
            )
            .map_err(afk_error)?
        }
        AfkAction::Off {
            quote,
            session,
            harness,
            format: _,
        } => {
            let quote = quote
                .as_deref()
                .ok_or_else(|| afk_refusal(cort::afk::quote_required()))?;
            cort::afk::validate_field("--quote", quote).map_err(afk_refusal)?;
            session_default = session
                .or_else(|| std::env::var("CORT_SESSION").ok())
                .unwrap_or_default();
            cort::afk_store::off(quote, Some(&session_default), harness.as_deref())
                .map_err(afk_error)?
        }
        AfkAction::Status { format: _ } => cort::afk_store::status().map_err(memory_read_error)?,
        AfkAction::MaybeBack {
            session,
            prompt_sha256,
            away_id,
            harness,
            format: _,
        } => {
            let (session, away_id) = afk_child_args(&session, &prompt_sha256, &away_id)?;
            let written = cort::afk_store::maybe_back(
                Some(&session),
                harness.as_deref(),
                &prompt_sha256,
                &away_id,
            )
            .map_err(afk_error)?;
            if written.period_over {
                period_over = true;
            }
            written.status
        }
        AfkAction::BackDot {
            session,
            prompt_sha256,
            away_id,
            harness,
            format: _,
        } => {
            let (session, away_id) = afk_child_args(&session, &prompt_sha256, &away_id)?;
            let written = cort::afk_store::back_for_period(
                Some(&session),
                harness.as_deref(),
                &prompt_sha256,
                &away_id,
            )
            .map_err(afk_error)?;
            period_over = written.period_over;
            back_dot_wrote = written.wrote;
            written.status
        }
    };

    // Every successful verb refreshes the local snapshot (§4): the status a write just
    // produced, or the one a read just saw. A failed verb never reaches here.
    // A read is as of the clock before it; a write is as of the clock after it.
    let as_of_ns = if verb == "status" {
        before_ns
    } else {
        cort::afk_snapshot::now_ns()
    };
    cort::afk_snapshot::persist(&status, as_of_ns);
    // A delayed child whose period is over wrote nothing and still exits 0: the output and
    // the row say `period_over` instead of `ok`.
    let outcome = if period_over { "period_over" } else { "ok" };
    usage.args_summary = cort::afk::row_fields(verb, quoted, until_set, outcome).to_string();
    if format == Format::Lean {
        let lean = if period_over {
            format!("{}period_over\n", status.render_lean())
        } else {
            status.render_lean()
        };
        Ok(Emit {
            render_command: Some("afk-lean"),
            format,
            payload: json!({"lean": lean}),
        })
    } else {
        let mut payload = status.payload();
        if period_over {
            payload["outcome"] = json!("period_over");
        }
        if verb == "back-dot" {
            payload["wrote"] = json!(back_dot_wrote);
        }
        Ok(Emit {
            render_command: Some(if verb == "back-dot" {
                "afk-back-dot"
            } else {
                "afk-status"
            }),
            format,
            payload,
        })
    }
}

fn cmd_question(args: &[String], usage: &mut UsageEvent) -> Result<Emit, CortError> {
    use cort::question_store::{self, AddArgs, CloseReason, ListFilter};
    let a = QuestionArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("question", args, &QuestionArgs::command(), e))?;
    // The row names the verb and the declared harness only: question text, answers, quotes,
    // option text, search terms and labels are the user's words and never enter usage.db.
    let (verb, harness, root, format) = match &a.action {
        QuestionAction::Add {
            harness,
            root,
            format,
            ..
        } => ("add", harness, root, format),
        QuestionAction::List { root, format, .. } => ("list", &None, root, format),
        QuestionAction::Answer {
            harness,
            root,
            format,
            ..
        } => ("answer", harness, root, format),
        QuestionAction::Close {
            harness,
            root,
            format,
            ..
        } => ("close", harness, root, format),
    };
    let mut row = json!({"v": 1, "verb": verb});
    if let Some(h) = harness {
        row["harness_declared"] = json!(h);
    }
    usage.args_summary = row.to_string();
    usage.project_id = cort::memory_store::project(root).ok();
    let format = resolve_fmt(format.as_deref())?;
    let (render_command, payload) = match a.action {
        QuestionAction::Add {
            text,
            option,
            recommend,
            blocks,
            by,
            harness,
            force,
            root,
            format: _,
        } => {
            let options = option
                .iter()
                .map(|raw| parse_question_option(raw))
                .collect::<Result<Vec<_>, _>>()?;
            cort::question::validate_ask(
                &text,
                &options,
                recommend.as_deref(),
                blocks.as_deref(),
                by.as_deref(),
            )
            .map_err(memory_error)?;
            let args = AddArgs {
                text,
                options,
                recommend,
                blocks,
                by,
                harness,
                force,
            };
            (
                "question-add",
                question_store::add(&root, args).map_err(question_error)?,
            )
        }
        QuestionAction::List {
            id,
            open: _,
            answered,
            closed,
            all,
            terms,
            root,
            format: _,
        } => {
            let filter = if all {
                ListFilter::All
            } else if closed {
                ListFilter::Closed
            } else if answered {
                ListFilter::Answered
            } else {
                ListFilter::Open
            };
            let matching = (!terms.is_empty()).then(|| terms.join(" "));
            (
                "question-list",
                question_store::list(&root, filter, id.as_deref(), matching.as_deref())
                    .map_err(memory_read_error)?,
            )
        }
        QuestionAction::Answer {
            id,
            answer,
            quote,
            option,
            replace,
            harness,
            root,
            format: _,
        } => (
            "question-answer",
            question_store::answer(
                &root,
                &id,
                &answer,
                quote.as_deref(),
                option.as_deref(),
                replace,
                harness,
            )
            .map_err(question_error)?,
        ),
        QuestionAction::Close {
            id,
            reason,
            of,
            harness,
            root,
            format: _,
        } => {
            let reason = match reason.as_str() {
                "stale" => CloseReason::Stale,
                "moot" => CloseReason::Moot,
                _ => CloseReason::Duplicate,
            };
            (
                "question-close",
                question_store::close(&root, &id, reason, of.as_deref(), harness)
                    .map_err(question_error)?,
            )
        }
    };
    if verb == "add" {
        tag_question_add(&mut row, &payload);
        usage.args_summary = row.to_string();
    }
    Ok(Emit {
        render_command: Some(render_command),
        format,
        payload,
    })
}

/// Tag a `question add` usage row with the outcome `question_store::add` returned: the outcome
/// string (`added`/`exists`) and how many similar questions the new one was filed beside.
/// Outcome strings only -- never question text or ids.
fn tag_question_add(row: &mut serde_json::Value, payload: &serde_json::Value) {
    row["outcome"] = payload["outcome"].clone();
    row["similar_count"] = serde_json::json!(payload["similar"].as_array().map_or(0, Vec::len));
}

fn memory_error(message: String) -> CortError {
    CortError::new("memory_error", json!({"message":message}))
}

/// The structured length refusal of issue #14: `remind_too_long` with the argument,
/// its length in characters, the limit and the unit -- never a `memory_error` frame.
fn too_long_error(argument: &str, length: usize, limit: usize) -> CortError {
    CortError::new(
        "remind_too_long",
        json!({
            "argument": argument,
            "length": length,
            "limit": limit,
            "unit": "characters",
            "message": format!("{argument} is {length} characters; the limit is {limit} characters"),
        }),
    )
}

/// A `cort::remind` bounds refusal at the command line: too-long keeps its numbers,
/// everything else keeps the `memory_error` code-word frame it always had.
fn remind_validation_error(error: cort::remind::ValidationError) -> CortError {
    match error {
        cort::remind::ValidationError::TooLong {
            argument,
            length,
            limit,
        } => too_long_error(&argument, length, limit),
        cort::remind::ValidationError::Message(m) => memory_error(m),
    }
}

fn memory_read_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => {
            use cort::remote::ErrorKind;
            let mut detail =
                json!({"remote":kind.as_str(),"message":format!("remote: {}",kind.as_str())});
            if matches!(
                kind,
                ErrorKind::Unreachable | ErrorKind::Timeout | ErrorKind::Blocked
            ) {
                detail["hint"] = json!("Check harness network restrictions. Try one read-only cort role who probe with approved network access before diagnosing an outage. Verify uncertain writes before retrying.");
            }
            CortError::new("memory_remote_unavailable", detail)
        }
        // The same error, plus the statement the server refused.
        LedgerError::RemoteStatement(failure) => CortError::new(
            "memory_remote_unavailable",
            json!({"remote":"sql","message":"remote: sql","detail":failure.to_json()}),
        ),
        other => memory_ledger_error(other),
    }
}

fn memory_alias_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::Remote(kind) => memory_read_error(LedgerError::Remote(kind)),
        LedgerError::NotRecorded { kind } => CortError::new(
            "memory_alias_not_recorded",
            json!({"kind":kind.as_str(), "message":"nothing changed; re-run when the database is reachable"}),
        ),
        LedgerError::OutcomeUnknown { kind, .. } => CortError::new(
            "memory_alias_outcome_unknown",
            json!({"kind":kind.as_str(), "message":"the alias change may or may not have been applied; run `cort memory alias list` before re-running"}),
        ),
        LedgerError::Message(message) => memory_error(message),
        other => memory_ledger_error(other),
    }
}

fn memory_ledger_error(error: cort::memory_store::LedgerError) -> CortError {
    use cort::memory_store::LedgerError;
    match error {
        LedgerError::TooLong {
            argument,
            length,
            limit,
        } => too_long_error(&argument, length, limit),
        LedgerError::Message(message) => memory_error(message),
        // Only reads produce it, and a read's error is `memory_read_error`'s to word.
        LedgerError::RemoteStatement(failure) => {
            memory_read_error(LedgerError::RemoteStatement(failure))
        }
        LedgerError::Remote(kind) | LedgerError::NotRecorded { kind } => CortError::new(
            "memory_not_recorded",
            json!({"kind":kind.as_str(),
                "message":format!("not recorded: {}; nothing was saved locally; re-run the same command when the database is reachable",kind.as_str())}),
        ),
        LedgerError::CommittedUnverified { id, kind, .. } => CortError::new(
            "memory_committed_unverified",
            json!({"id":id,"kind":kind.as_str(),
                "message":format!("committed_unverified: {}; {id} was written but could not be read back; run `cort memory check` when the database is readable",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown {
            id,
            key: Some(key),
            kind,
        } => CortError::new(
            "memory_outcome_unknown",
            json!({"id":id,"key":key,"kind":kind.as_str(),
                "message":format!("outcome unknown: {}; {id} may or may not have been written; run `cort memory recall \"{key}\"` before re-running",kind.as_str())}),
        ),
        LedgerError::OutcomeUnknown { .. } => memory_error("invalid memory outcome".into()),
        LedgerError::SupersedesMissing { superseded } => {
            // Affected 0 proves only that the condition failed: for a resolution, that at least
            // one of the ids is missing, not which.
            let message = match superseded.as_slice() {
                [one] => format!(
                    "supersedes_missing: {one} is not in the shared database; nothing was recorded"
                ),
                many => format!(
                    "supersedes_missing: not all of {} are in the shared database; nothing was recorded",
                    many.join(", ")
                ),
            };
            let detail = if superseded.len() == 1 {
                json!({"superseded":superseded[0],"message":message})
            } else {
                json!({"superseded":superseded,"message":message})
            };
            CortError::new("memory_supersedes_missing", detail)
        }
        LedgerError::ChainTaken {
            key,
            existing_id,
            resolution,
        } => {
            let message = if resolution {
                format!("another resolution of these entries for key \"{key}\" was recorded first ({existing_id}); nothing was written; recall it and tell the user which claim now holds instead of resolving again")
            } else {
                format!("another entry for key \"{key}\" was recorded first ({existing_id}); nothing was written; recall it and ask the user which holds before superseding")
            };
            CortError::new(
                "memory_key_taken",
                json!({"key":key,"existing_id":existing_id,"message":message}),
            )
        }
        LedgerError::Refused {
            code,
            message,
            detail,
        } => {
            let mut body = json!({"message": message});
            if let (Some(map), Some(extra)) = (body.as_object_mut(), detail.as_object()) {
                for (k, v) in extra {
                    map.insert(k.clone(), v.clone());
                }
            }
            CortError::new(code, body)
        }
        LedgerError::Conflict {
            id,
            key,
            active_ids,
        } => {
            let message = format!(
                "conflict: {id} was recorded, but key \"{key}\" now has {} active entries; settle them with `cort memory resolve`",
                active_ids.len()
            );
            CortError::new(
                "memory_conflict",
                json!({"id":id,"key":key,"active_ids":active_ids,"message":message}),
            )
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct MeasureArgs {
    #[command(subcommand)]
    action: MeasureAction,
}

#[derive(Subcommand, Debug)]
enum MeasureAction {
    Configure {
        #[arg(long)]
        url: String,
        #[arg(long, required = true)]
        token_stdin: bool,
    },
    /// Local detail for one transcript (session id) or one compaction (boundary uuid).
    Show { id: String },
    /// Read local collection state and check remote indexes.
    Status {
        #[arg(short = 'f', long = "format", default_value = "json", value_parser = ["json", "lean"])]
        format: String,
    },
    /// Scan local transcripts and upload them to the measurement store.
    Record,
    /// Scan local transcripts and upload batch events; a kicked child appends at most one line.
    Collect {
        #[arg(long)]
        background: bool,
    },
    /// Observe recently used indexes, read-only, and write local index_health_log; no network.
    Health {
        /// For the kicked child: append the result to measure.log without stdout.
        #[arg(long)]
        background: bool,
    },
    /// Manually install or remove the legacy cron entry; hooks' kick is the only automatic trigger.
    Cron {
        #[arg(long, group = "cron_action")]
        install: bool,
        #[arg(long, group = "cron_action")]
        uninstall: bool,
        #[arg(long, group = "cron_action")]
        status: bool,
        /// For manual install, skip when the measurement store is not configured.
        #[arg(long)]
        if_configured: bool,
        /// The command the crontab line runs: the installed shim. Required, never `current_exe()`.
        #[arg(long)]
        command_prefix: Option<String>,
    },
    /// Cross-machine report with compaction cost and gate handoff sections.
    Report {
        #[arg(long, default_value_t = 7)]
        days: i64,
        #[arg(long, default_value_t = 30)]
        compaction_days: i64,
        #[arg(long)]
        json: bool,
    },
}

/// Where events come from on this machine; `None` when even the default `usage.db` path is unknown.
fn event_inputs() -> Option<cort::telemetry::UploadInputs> {
    Some(cort::telemetry::UploadInputs {
        usage_db: usage::usage_db_path()?,
        cost_dir: cort::telemetry::default_cost_dir(),
        progress_path: cort::data_dir::data_dir().join("measure-progress.json"),
        machine_id: usage::machine_id().to_string(),
    })
}

/// A failed event step does not fail `record` (the compaction rows are independent),
/// so it must not pass silently either: say so on stderr.
fn warn_events(scan: &cort::measure::ScanSummary) {
    if let Some(events) = &scan.events {
        if events["status"] != "uploaded" {
            eprintln!("measure record: events not uploaded: {events}");
        }
    }
}

fn manual_error(error: cort::collect::ManualError, ordinary_code: &'static str) -> CortError {
    let code = if error.code() == "measure_collect_busy" {
        error.code()
    } else {
        ordinary_code
    };
    CortError::new(code, json!({"message":error.message()}))
}

/// A store failure from a human-run measure command. A remote one is named by its kind only;
/// anything the kind cannot place is not called a remote outage, and keeps its message.
fn measure_remote_error(message: String, local: Option<Value>) -> CortError {
    let kind = cort::measure_store::remote_error_kind(&message);
    let (code, mut detail) = if kind == "other" {
        ("measure_error", json!({"message": message}))
    } else {
        ("measure_remote_unavailable", json!({"kind": kind}))
    };
    if let Some(local) = local {
        detail["local"] = local;
    }
    CortError::new(code, detail)
}

/// `code` is the one each command reports for an unconfigured store, checked before any lock:
/// `measure_not_configured` for `status`,
/// `measure_error` everywhere else.
fn require_measure_config(code: &'static str) -> Result<(), CortError> {
    if cort::measure_store::is_configured() {
        Ok(())
    } else {
        Err(CortError::new(
            code,
            json!({
                "message": "Turso measurement is not configured; run `cort measure configure --url URL --token-stdin`"
            }),
        ))
    }
}

fn cmd_measure(args: &[String], _usage: &mut UsageEvent) -> Result<Emit, CortError> {
    let a = MeasureArgs::try_parse_from(args.iter())
        .map_err(|e| clap_fail("measure", args, &MeasureArgs::command(), e))?;
    let value = match a.action {
        MeasureAction::Configure { url, token_stdin } => {
            if !token_stdin {
                return Err(CortError::new(
                    "measure_error",
                    json!({"message":"pass --token-stdin"}),
                ));
            }
            let mut token = String::new();
            std::io::stdin()
                .read_to_string(&mut token)
                .map_err(|e| CortError::new("measure_error", json!({"message":e.to_string()})))?;
            let path = cort::measure_store::configure(&url, &token)
                .map_err(|m| CortError::new("measure_error", json!({"message":m})))?;
            // Collection is kicked by the hook, so the legacy cron entry is no longer wanted:
            // say whether one is still there and how to retire it. Never touch the crontab here
            // and never fail configure over it.
            let mut value = json!({"status":"configured","path":path});
            match cort::cron::read_crontab() {
                Ok(text) => {
                    let installed = text.lines().any(cort::cron::is_measure_entry);
                    value["cron_installed"] = json!(installed);
                    if installed {
                        value["next"] = json!("cort measure cron --uninstall");
                    }
                }
                Err(e) => {
                    value["cron_installed"] = Value::Null;
                    value["cron_error"] = json!(e.message());
                }
            }
            value
        }
        MeasureAction::Show { id } => {
            cort::measure::compaction_details(&cort::measure::claude_projects_dir(), &id)
                .map_err(|m| CortError::new("measure_error", json!({"message":m})))?
        }
        MeasureAction::Status { format } => {
            require_measure_config("measure_not_configured")?;
            let paths = cort::collect::KickPaths::current().ok_or_else(|| {
                CortError::new(
                    "measure_error",
                    json!({"message":"usage.db path unavailable"}),
                )
            })?;
            let mut value = cort::collect::collection_status(&paths);
            value["progress"] = json!(match cort::measure_progress::load(
                &paths.data_dir.join("measure-progress.json")
            ) {
                cort::measure_progress::Load::Loaded(_) => "loaded",
                cort::measure_progress::Load::Missing => "missing",
                cort::measure_progress::Load::Corrupt => "corrupt",
            });
            match cort::measure_store::read_measure_store(|store| store.index_names()) {
                Ok(names) => {
                    value["remote"] = json!({
                        "missing_indexes": cort::measure_store::missing_indexes(&names)
                    })
                }
                Err(message) => {
                    value["remote"] =
                        json!({"error": cort::measure_store::remote_error_kind(&message)});
                    return Err(measure_remote_error(message, Some(value)));
                }
            }
            if format == "lean" {
                return Ok(Emit {
                    render_command: Some("internal-shim-lean"),
                    format: Format::Json,
                    payload: json!({"lean": cort::measure::render_status(&value)}),
                });
            }
            value
        }
        MeasureAction::Cron {
            install,
            uninstall,
            status,
            if_configured,
            command_prefix,
        } => {
            let fail = |m: &str| CortError::new("measure_error", json!({"message":m}));
            let need_prefix = || {
                command_prefix
                    .clone()
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| fail("pass --command-prefix"))
            };
            let action = if install {
                cort::cron::CronAction::Install {
                    prefix: need_prefix()?,
                    if_configured,
                }
            } else if uninstall {
                cort::cron::CronAction::Uninstall
            } else if status {
                cort::cron::CronAction::Status {
                    prefix: need_prefix()?,
                }
            } else {
                return Err(fail("pass one of --install, --uninstall, --status"));
            };
            // The error envelope goes to stdout; callers that capture only stderr (the upgrader)
            // would otherwise warn with an empty reason.
            let value = cort::cron::run(action).map_err(|m| {
                eprintln!("measure cron: {m}");
                fail(&m)
            })?;
            if value["status"] == "skipped" {
                return Ok(Emit {
                    render_command: Some("internal-shim-lean"),
                    format: Format::Json,
                    payload: json!({"lean": value["message"]}),
                });
            }
            value
        }
        MeasureAction::Record => {
            require_measure_config("measure_error")?;
            let paths = cort::collect::KickPaths::current().ok_or_else(|| {
                CortError::new("measure_error", json!({"message":"cannot locate usage.db"}))
            })?;
            let cfg = cort::collect::CollectConfig::from_env();
            let now_ms = usage::now_ms();
            let input = cort::measure::RecordInputs {
                projects_dir: cort::measure::claude_projects_dir(),
                marks_path: cort::measure::Watermarks::default_path(),
                machine_id: usage::machine_id().to_string(),
                host: cort::measure::host_name(),
                cort_commit: cort::BUILD_COMMIT.into(),
                now_ms,
                events: event_inputs(),
                health: None,
            };
            let (scan, outcome) = cort::collect::run_manual(
                &mut || {
                    cort::measure_store::open_measure_store_within_timeout(
                        std::time::Duration::from_millis(cfg.manual_wait_ms),
                        std::time::Duration::from_millis(cfg.net_timeout_ms),
                    )
                },
                &paths,
                now_ms,
                &cfg,
                &mut |store| {
                    let (scan, outcome) =
                        cort::measure::record_with_scan(store, &input).map_err(|e| {
                            let kind = cort::collect::classify_error(&e);
                            (e, kind)
                        })?;
                    let failure = match &outcome {
                        cort::measure::RecordOutcome::Uploaded => None,
                        cort::measure::RecordOutcome::UploadFailed { kind, .. } => Some(*kind),
                    };
                    Ok(cort::collect::ManualStep {
                        events: scan.events.clone(),
                        failure,
                        value: (scan, outcome),
                    })
                },
            )
            .map_err(|e| manual_error(e, "measure_error"))?;
            warn_events(&scan);
            match outcome {
                cort::measure::RecordOutcome::Uploaded => {
                    json!({"status":"recorded","scan":scan.to_json()})
                }
                cort::measure::RecordOutcome::UploadFailed { kind: _, error } => {
                    return Err(CortError::new(
                        "measure_upload_failed",
                        json!({"message": error, "scan": scan.to_json()}),
                    ));
                }
            }
        }
        MeasureAction::Collect { background } => {
            let now_ms = usage::now_ms();
            let paths = cort::collect::KickPaths::current().ok_or_else(|| {
                CortError::new(
                    "measure_collect_failed",
                    json!({"message":"cannot locate usage.db"}),
                )
            })?;
            let cfg = cort::collect::CollectConfig::from_env();
            let harness = std::env::var(cort::collect::HARNESS_ENV)
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            // run_collect holds measure-collect.lock before this opener obtains measure.lock.
            let mut opener = || {
                cort::measure_store::open_measure_store_within_timeout(
                    std::time::Duration::from_millis(cfg.manual_wait_ms),
                    std::time::Duration::from_millis(cfg.net_timeout_ms),
                )
            };
            let run = if background {
                cort::collect::run_background_collect(&mut opener, &paths, &harness, now_ms, &cfg)
                    .map_err(|message| {
                    CortError::new("measure_collect_failed", json!({"message":message}))
                })?
            } else {
                cort::collect::run_collect(&mut opener, &paths, &harness, now_ms, &cfg, false)
            };
            run.summary
        }
        MeasureAction::Health { background } => {
            let now_ms = usage::now_ms();
            let result = cort::collect::KickPaths::current()
                .ok_or_else(|| "cannot locate usage.db".to_string())
                .and_then(|paths| {
                    cort::health::run_health(
                        &paths,
                        usage::machine_id(),
                        usage::machine_id_source(),
                        now_ms,
                        &cort::collect::CollectConfig::from_env(),
                        &mut cort::collect::DetachedSpawner,
                    )
                });
            // Every worker Err means this pass did not finish and did not advance its cursor.
            let (summary, error) = match result {
                Ok(run) => (
                    json!({"lane":"health","ts_ms":now_ms,"observed":run.observed,
                        "written":run.written,"unmapped":run.unmapped,
                        "skipped_busy":run.skipped_busy}),
                    None,
                ),
                Err(message) => (
                    json!({"lane":"health","ts_ms":now_ms,"error":message}),
                    Some(message),
                ),
            };
            if background {
                cort::collect::append_measure_log(
                    &cort::data_dir::data_dir(),
                    &summary.to_string(),
                )
                .map_err(|message| {
                    CortError::new("measure_health_failed", json!({"message":message}))
                })?;
            }
            if let Some(message) = error {
                return Err(CortError::new(
                    "measure_health_failed",
                    json!({"message":message}),
                ));
            }
            summary
        }
        MeasureAction::Report {
            days,
            compaction_days,
            json: as_json,
        } => {
            require_measure_config("measure_error")?;
            let now_ms = usage::now_ms();
            // Always a value when run here, so the first section is never silently missing.
            let collection = Some(match cort::collect::KickPaths::current() {
                Some(paths) => cort::collect::collection_status(&paths),
                None => json!({"unavailable": "cannot locate usage.db"}),
            });
            let value = cort::measure_store::with_turso_store(|store| {
                cort::measure::report(
                    store,
                    &cort::measure::ReportInputs {
                        days,
                        compaction_days,
                        now_ms,
                        collection,
                    },
                )
            })
            .map_err(|m| measure_remote_error(m, None))?;
            if !as_json {
                use std::io::IsTerminal;
                let color =
                    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
                // Advisory ilogpipe grading of the aggregate summary (#22), lean text only:
                // any failure leaves the rendered report byte-identical.
                let mut lean = cort::measure::render_report(&value, color);
                if let Some(grading) = cort::measure::grade_report_warnings(&value) {
                    lean.push_str(&grading);
                    lean.push('\n');
                }
                return Ok(Emit {
                    render_command: Some("internal-shim-lean"),
                    format: Format::Json,
                    payload: json!({"lean": lean}),
                });
            }
            value
        }
    };
    Ok(Emit {
        render_command: None,
        format: Format::Json,
        payload: value,
    })
}

/// The format to render an error in when parsing itself failed and no parsed `--format`
/// exists: the words are read the way clap reads them -- `-f lean` and `--format lean` as
/// pairs, `-f=lean`, `-flean` and `--format=lean` attached (clap strips a leading `=` from an
/// attached short value) -- and never past a `--`, after which the words are a value, not
/// cort's to interpret (`cort hook-gate set -- /path/gate --format lean` configures a gate
/// that takes `--format`).
fn peek_format(args: &[String]) -> Format {
    let tokens: Vec<&String> = before_separator(args).collect();
    let mut i = 0;
    while i < tokens.len() {
        let value = if tokens[i] == "-f" || tokens[i] == "--format" {
            i += 1;
            tokens.get(i).map(|v| v.as_str())
        } else {
            tokens[i]
                .strip_prefix("--format=")
                .or_else(|| tokens[i].strip_prefix("-f="))
                .or_else(|| tokens[i].strip_prefix("-f"))
        };
        if let Some(fmt) = value.and_then(|v| parse_format(Some(v))) {
            return fmt;
        }
        i += 1;
    }
    Format::Json
}

fn main() {
    let started = Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let recall_hook = args.first().is_some_and(|a| a == "hook-recall");
    let wake_hook = args.first().is_some_and(|a| a == "hook-wake");
    let end_hook = args
        .first()
        .is_some_and(|a| a == "hook-snap" || a == "hook-sleep");
    // Tests reach the end of the recall budget without waiting for it: the run counts as already
    // this old, so the deadline and the watchdog move together. Release builds never read it.
    #[cfg(debug_assertions)]
    let started = std::env::var("CORT_TEST_RECALL_SPENT_MS")
        .ok()
        .filter(|_| recall_hook)
        .and_then(|v| v.parse::<u64>().ok())
        .and_then(|ms| started.checked_sub(Duration::from_millis(ms)))
        .unwrap_or(started);
    // The same for `hook-remind`'s wait on its own writes (`REMIND_LEAVE_AFTER`).
    #[cfg(debug_assertions)]
    let started = std::env::var("CORT_TEST_REMIND_SPENT_MS")
        .ok()
        .filter(|_| args.first().is_some_and(|a| a == "hook-remind"))
        .and_then(|v| v.parse::<u64>().ok())
        .and_then(|ms| started.checked_sub(Duration::from_millis(ms)))
        .unwrap_or(started);
    let claim = Arc::new(AtomicBool::new(false));
    if recall_hook {
        // The process must never hold up a session start, even if stdin or storage stalls.
        // It fires a margin after the recall deadline, so a read the deadline allows still gets to
        // print its notice and row. Winning the claim starts a best-effort watchdog row writer
        // on another thread; losing means the main path is writing stdout and its row. Either
        // writer gets at most the write grace more before exit, including a stuck pipe or
        // usage.db; the watchdog row writer's completion ends the wait early.
        // Deadline + margin + grace = 13.2 s, inside the 15 s recall hook limit. A harness entry
        // still holding the old 5 s limit kills the process before any of this fires.
        let watchdog_claim = Arc::clone(&claim);
        let watchdog_args = args.clone();
        let delay = cort::remote::RECALL_DEADLINE + cort::remote::RECALL_WATCHDOG_MARGIN;
        // Integration tests need a watchdog that beats a bounded local TLS blackhole.
        // Release builds never read this override; debug builds can only shorten the wait.
        #[cfg(debug_assertions)]
        let delay = std::env::var("CORT_TEST_RECALL_WATCHDOG_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms).min(delay))
            .unwrap_or(delay);
        let write_grace = cort::remote::RECALL_WRITE_GRACE;
        // Slow debug writes may use a longer grace in tests. Release builds never read it.
        // Capped so `Instant + grace` cannot overflow and kill the watchdog thread.
        #[cfg(debug_assertions)]
        let write_grace = std::env::var("CORT_TEST_RECALL_WRITE_GRACE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms.min(60_000)))
            .unwrap_or(write_grace);
        if std::thread::Builder::new()
            .name("hook-recall-watchdog".into())
            .spawn(move || {
                std::thread::sleep(delay.saturating_sub(started.elapsed()));
                let exit_at = Instant::now() + write_grace;
                if watchdog_claim
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let snapshot = cort::remote::network_snapshot();
                    let (done_tx, done_rx) = std::sync::mpsc::channel();
                    let _ = std::thread::Builder::new()
                        .name("hook-recall-watchdog-row".into())
                        .spawn(move || {
                            // Never read stdin or wait for its parser. If it has not published
                            // attribution, explicitly record that the harness is unknown.
                            let mut row = RECALL_WATCHDOG_ROW.get().cloned().unwrap_or_else(|| {
                                let declared =
                                    HookSuggestArgs::try_parse_from(watchdog_args.iter().skip(1))
                                        .ok()
                                        .and_then(|a| a.harness);
                                hook_row("watchdog", "unknown", declared.as_deref(), None)
                            });
                            cort::hook_recall::add_network_timings(&mut row, "watchdog", snapshot);
                            let mut usage_ev = usage_from_args(&watchdog_args);
                            usage_ev.project_id = RECALL_WATCHDOG_PROJECT.get().cloned();
                            usage_ev.args_summary = row.to_string();
                            finish_record(&usage_ev, "ok", None, 0);
                            let _ = done_tx.send(());
                        });
                    let _ = done_rx.recv_timeout(exit_at.saturating_duration_since(Instant::now()));
                } else {
                    std::thread::sleep(exit_at.saturating_duration_since(Instant::now()));
                }
                std::process::exit(0);
            })
            .is_err()
        {
            let mut usage_ev = usage_from_args(&args);
            usage_ev.args_summary = hook_row("failed", "unspecified", None, None).to_string();
            finish_record(&usage_ev, "ok", None, 0);
            return;
        }
    }
    if wake_hook {
        // The wake brief has its own, shorter budget than recall's: a watchdog that ends the run
        // at `WAKE_WATCHDOG` without printing anything, inside the 15 s hook limit. Winning the
        // claim means the main path has not started writing, so no stdout is written, but the
        // run still leaves one `watchdog` usage row (the way recall's watchdog does, on a thread
        // of its own so a stuck database cannot hold the exit) within `WAKE_WRITE_GRACE`; losing
        // means the main path is writing, and it gets the same grace before the process ends.
        // The network deadline (`WAKE_DEADLINE`) normally ends the run first; this covers what it
        // cannot bound -- a stalled stdin, a resolver, the local clock. Debug builds read a
        // shorter delay for tests (`CORT_TEST_WAKE_WATCHDOG_MS`; its companion
        // `CORT_TEST_WAKE_PROBE_RESERVE_MS` raises the probe reserve, see `wake::probe_reserve`).
        let watchdog_claim = Arc::clone(&claim);
        let watchdog_args = args.clone();
        let delay = cort::wake::WAKE_WATCHDOG;
        #[cfg(debug_assertions)]
        let delay = std::env::var("CORT_TEST_WAKE_WATCHDOG_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms).min(delay))
            .unwrap_or(delay);
        let _ = std::thread::Builder::new()
            .name("hook-wake-watchdog".into())
            .spawn(move || {
                std::thread::sleep(delay.saturating_sub(started.elapsed()));
                let exit_at = Instant::now() + cort::wake::WAKE_WRITE_GRACE;
                if watchdog_claim
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let (done_tx, done_rx) = std::sync::mpsc::channel();
                    let _ = std::thread::Builder::new()
                        .name("hook-wake-watchdog-row".into())
                        .spawn(move || {
                            // Never wait on stdin's parser: with no published attribution the
                            // row says the harness is unknown.
                            let row = WAKE_WATCHDOG_ROW.get().cloned().unwrap_or_else(|| {
                                let declared =
                                    HookSuggestArgs::try_parse_from(watchdog_args.iter().skip(1))
                                        .ok()
                                        .and_then(|a| a.harness);
                                let mut row =
                                    hook_row("watchdog", "unknown", declared.as_deref(), None);
                                row["v"] = json!(1);
                                row
                            });
                            let mut usage_ev = usage_from_args(&watchdog_args);
                            usage_ev.project_id = WAKE_WATCHDOG_PROJECT.get().cloned();
                            usage_ev.args_summary = row.to_string();
                            finish_record(&usage_ev, "ok", None, 0);
                            let _ = done_tx.send(());
                        });
                    let _ = done_rx.recv_timeout(exit_at.saturating_duration_since(Instant::now()));
                } else {
                    std::thread::sleep(exit_at.saturating_duration_since(Instant::now()));
                }
                cort::probe::kill_active_probe_group();
                cort::zonein::kill_active_board_group();
                std::process::exit(0);
            });
    }
    if end_hook {
        let watchdog_claim = Arc::clone(&claim);
        let watchdog_args = args.clone();
        let delay = cort::wake::HOOK_END_WATCHDOG;
        #[cfg(debug_assertions)]
        let delay = std::env::var("CORT_TEST_END_WATCHDOG_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms).min(delay))
            .unwrap_or(delay);
        let _ = std::thread::Builder::new()
            .name("hook-end-watchdog".into())
            .spawn(move || {
                std::thread::sleep(delay.saturating_sub(started.elapsed()));
                let exit_at = Instant::now() + cort::wake::WAKE_WRITE_GRACE;
                if watchdog_claim
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let (done_tx, done_rx) = std::sync::mpsc::channel();
                    let _ = std::thread::Builder::new()
                        .name("hook-end-watchdog-row".into())
                        .spawn(move || {
                            let row = END_WATCHDOG_ROW.get().cloned().unwrap_or_else(|| {
                                let declared =
                                    HookSuggestArgs::try_parse_from(watchdog_args.iter().skip(1))
                                        .ok()
                                        .and_then(|a| a.harness);
                                let mut row =
                                    hook_row("watchdog", "unknown", declared.as_deref(), None);
                                row["v"] = json!(1);
                                row
                            });
                            let mut usage_ev = usage_from_args(&watchdog_args);
                            usage_ev.project_id = END_WATCHDOG_PROJECT.get().cloned();
                            usage_ev.args_summary = row.to_string();
                            finish_record(&usage_ev, "ok", None, 0);
                            let _ = done_tx.send(());
                        });
                    let _ = done_rx.recv_timeout(exit_at.saturating_duration_since(Instant::now()));
                } else {
                    std::thread::sleep(exit_at.saturating_duration_since(Instant::now()));
                }
                std::process::exit(0);
            });
    }
    // A kicked `measure {health,collect} --background` child prints nothing on any path, the early
    // `--help`/`--version` returns included: its stdio is null and `measure.log` is its only output.
    let background_measure = args.first().is_some_and(|a| a == "measure")
        && args.get(1).is_some_and(|a| a == "health" || a == "collect")
        && args
            .iter()
            .any(|a| a == "--background" || a.starts_with("--background="));
    let background_notes = args.first().is_some_and(|a| a == "memory")
        && args.get(1).is_some_and(|a| a == "notes")
        && args.get(2).is_some_and(|a| a == "upload")
        && args.iter().any(|a| a == "--background");
    // A kicked `cort role renew --background` child is a hook's: it prints nothing and exits 0
    // on every path, the `--help` early return included. Only the bare flag counts: clap's
    // `--background` takes no value, so `--background=false` is an ordinary argument error.
    let background_role = args.first().is_some_and(|a| a == "role")
        && args.get(1).is_some_and(|a| a == "renew")
        && args.iter().any(|a| a == "--background");
    let background_quiet = background_measure || background_notes || background_role;
    if wants_help(&args) {
        let usage = if args.first().is_some_and(|a| a == "memory") {
            narrow_usage(memory_usage_value(), &args[1..])
        } else if args.first().is_some_and(|a| a == "question") {
            narrow_usage(question_usage_value(), &args[1..])
        } else if args.first().is_some_and(|a| a == "remind") {
            narrow_usage(remind_usage_value(), &args[1..])
        } else if args.first().is_some_and(|a| a == "afk") {
            narrow_usage(afk_usage_value(), &args[1..])
        } else if args.first().is_some_and(|a| a == "role") {
            narrow_usage(role_usage_value(), &args[1..])
        } else if args.first().is_some_and(|a| a == "handoff") {
            narrow_usage(handoff_usage_value(), &args[1..])
        } else if args.first().is_some_and(|a| a == "wake") {
            narrow_usage(wake_usage_value(), &args[1..])
        } else {
            narrow_usage(usage_value(), &args)
        };
        if !background_quiet {
            write_stdout(&render(None, Format::Json, &usage));
        }
        return;
    }
    // Before `usage_from_args`, for the reason `--help` is: asking a binary its version must not
    // create a cache directory, a project database or a usage row.
    if wants_version(&args) {
        if !background_quiet {
            println!(
                "cort {} (rust, {})",
                env!("CARGO_PKG_VERSION"),
                cort::short_commit(cort::BUILD_COMMIT)
            );
        }
        return;
    }
    let mut usage_ev = usage_from_args(&args);
    match dispatch(&args, &mut usage_ev, started) {
        Ok(emitted) => {
            let rendered = render_emit(&emitted);
            if usage_ev.command == "hook-continue" {
                // The exit code is the answer, so the row may not hold it up: a busy usage.db
                // gets a second, inside the entry's 5 s.
                eprint!("{rendered}");
                let code = if rendered.is_empty() { 0 } else { 2 };
                let bytes_out = rendered.len();
                let (done, wait) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    finish_record(&usage_ev, "ok", None, bytes_out);
                    let _ = done.send(());
                });
                let _ = wait.recv_timeout(Duration::from_secs(1));
                std::process::exit(code);
            }
            if (recall_hook || wake_hook || end_hook)
                && claim
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                loop {
                    std::thread::park();
                }
            }
            if !background_quiet && write_stdout(&rendered) {
                commit_shown_ask();
            }
            let bytes_out = if background_quiet { 0 } else { rendered.len() };
            if usage_ev.command == "hook-remind" {
                // Its answer is out; what is left only writes to disk, so it must not be what
                // the harness waits for (see `write_after_remind`).
                write_after_remind(started, || {
                    cort::hook_trace::phase("usage");
                    finish_record(&usage_ev, "ok", None, bytes_out);
                    cort::hook_trace::phase("after");
                    run_after_output();
                    record_unfinished_reminds();
                    cort::hook_trace::finish();
                });
            } else {
                finish_record(&usage_ev, "ok", None, bytes_out);
                // Only here: never after an error, and never when the watchdog won the claim
                // (that case parked above).
                run_after_output();
            }
        }
        Err(err) => {
            // `cmd_hook_recall` answers every outcome with Ok today, but an error here must still
            // yield to a watchdog that already claimed the exit and wrote its row.
            if (recall_hook || wake_hook || end_hook)
                && claim
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                loop {
                    std::thread::park();
                }
            }
            let format = peek_format(&args);
            // Both formats end in one `error:` line on stderr, printed last, so it is what a
            // caller piping `2>&1 | tail -1` sees (see `ErrorOutput`).
            let rendered = match render_error(format, &err) {
                ErrorOutput::Both { stdout, stderr } => {
                    if !background_quiet {
                        write_stdout(&stdout);
                        eprint!("{stderr}");
                    }
                    // `bytes_out` stays the envelope alone, comparable with the rows before the line.
                    stdout.len()
                }
                ErrorOutput::Stderr(line) => {
                    if !background_quiet {
                        eprint!("{line}");
                    }
                    line.len()
                }
            };
            finish_record(
                &usage_ev,
                "error",
                Some(&err.code),
                if background_quiet { 0 } else { rendered },
            );
            // A kicked `role renew --background` is a hook's: clap and format errors included,
            // it exits 0 and says nothing.
            std::process::exit(if background_role { 0 } else { 1 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{lifecycle_error, memory_alias_error, memory_ledger_error};
    use cort::memory_store::LedgerError;
    use cort::remote::ErrorKind;
    use serde_json::json;

    #[test]
    fn read_error_guidance_is_limited_to_transport_and_access_failures() {
        use ErrorKind::*;
        for kind in [
            Unreachable,
            Timeout,
            Blocked,
            Unauthorized,
            Busy,
            Constraint,
            Sql,
        ] {
            let error = super::memory_read_error(LedgerError::Remote(kind));
            assert_eq!(error.code, "memory_remote_unavailable");
            let mut detail = error.detail;
            if matches!(kind, Unreachable | Timeout | Blocked) {
                let hint = detail.as_object_mut().unwrap().remove("hint").unwrap();
                let text = hint.as_str().unwrap();
                assert!(text.contains("read-only cort role who"));
                assert!(text.contains("approved network"));
                assert!(!text.contains("://"));
            }
            assert_eq!(
                detail,
                json!({"remote":kind.as_str(),"message":format!("remote: {}",kind.as_str())})
            );
        }
    }

    #[test]
    fn record_and_resolve_scope_defaults_to_project_and_refuses_unknown_values() {
        use clap::Parser as _;
        let parse = |scope: Option<&str>| {
            let mut args = vec!["record", "--key", "k", "--claim", "c"];
            if let Some(scope) = scope {
                args.push("--scope");
                args.push(scope);
            }
            super::MemoryArgs::try_parse_from(args)
        };
        let scope_of = |parsed: super::MemoryArgs| match parsed.action {
            super::MemoryAction::Record { scope, .. } => scope,
            _ => panic!("expected a record action"),
        };
        assert_eq!(scope_of(parse(None).unwrap()), "project");
        assert_eq!(scope_of(parse(Some("global")).unwrap()), "global");
        assert_eq!(scope_of(parse(Some("project")).unwrap()), "project");
        // An unknown --scope is a usage error before any read (§2).
        assert!(parse(Some("everywhere")).is_err());
        let resolve = super::MemoryArgs::try_parse_from([
            "resolve",
            "--key",
            "k",
            "--claim",
            "c",
            "--supersedes",
            "aaaaaaaa",
            "--supersedes",
            "bbbbbbbb",
            "--scope",
            "global",
        ])
        .unwrap();
        assert!(matches!(
            resolve.action,
            super::MemoryAction::Resolve {
                scope,
                ..
            } if scope == "global"
        ));
    }

    #[test]
    fn record_tag_is_repeatable_and_resolve_refuses_it() {
        // 2b t3 (§3.1, a23): `record --tag` is repeatable; `resolve` gains NO `--tag`
        // in 2b, so clap refuses it there. A tagless record parses with an empty list,
        // which is what keeps its path byte-identical to before 2b.
        use clap::Parser as _;
        let parsed = super::MemoryArgs::try_parse_from([
            "record",
            "--key",
            "k",
            "--claim",
            "c",
            "--tag",
            "area=deploy",
            "--tag",
            "env=prod",
        ])
        .unwrap();
        match parsed.action {
            super::MemoryAction::Record { tag, .. } => {
                assert_eq!(tag, ["area=deploy", "env=prod"]);
            }
            _ => panic!("expected a record action"),
        }
        let plain =
            super::MemoryArgs::try_parse_from(["record", "--key", "k", "--claim", "c"]).unwrap();
        assert!(matches!(plain.action, super::MemoryAction::Record { tag, .. } if tag.is_empty()));
        assert!(super::MemoryArgs::try_parse_from([
            "resolve",
            "--key",
            "k",
            "--claim",
            "c",
            "--supersedes",
            "aaaaaaaa",
            "--supersedes",
            "bbbbbbbb",
            "--tag",
            "area=deploy",
        ])
        .is_err());
        // There is also no `--tag-remove` on record in 2b (§3.1 pins sets only there;
        // mixed set+remove is the `tag` verb's grammar).
        assert!(super::MemoryArgs::try_parse_from([
            "record",
            "--key",
            "k",
            "--claim",
            "c",
            "--tag-remove",
            "area",
        ])
        .is_err());
    }

    #[test]
    fn recall_tag_is_repeatable_bare_or_valued() {
        // 2b t4 (§4.2): `recall --tag` is repeatable, bare or `name=value`, and a tagless
        // recall parses with an empty list — the byte-identical no-flag path.
        use clap::Parser as _;
        let parsed = super::MemoryArgs::try_parse_from([
            "recall",
            "deploy",
            "--tag",
            "area=deploy",
            "--tag",
            "machine",
            "--keys",
        ])
        .unwrap();
        match parsed.action {
            super::MemoryAction::Recall { tag, keys, .. } => {
                assert_eq!(tag, ["area=deploy", "machine"]);
                assert!(keys);
            }
            _ => panic!("expected a recall action"),
        }
        let plain = super::MemoryArgs::try_parse_from(["recall", "deploy"]).unwrap();
        assert!(matches!(plain.action, super::MemoryAction::Recall { tag, .. } if tag.is_empty()));
    }

    #[test]
    fn record_tag_partial_commit_renders_through_the_refusal_shape() {
        // 2b t3 (§3.1/§3.3): the partial commit rides the existing refusal machinery —
        // code `memory_tag_not_recorded`, detail flattened beside the message, exit
        // shape identical to every other refusal. Nothing is promised beyond what the
        // detail says landed.
        let error = super::memory_ledger_error(cort::memory_store::LedgerError::Refused {
            code: "memory_tag_not_recorded",
            message: "entry e1 was recorded but tags landed on e1 (area); env was not \
                      recorded; nothing was rolled back; complete it with `cort memory tag e1 env=prod`"
                .to_string(),
            detail: json!({"id": "e1", "tags_written": ["area"], "tags_missing": ["env"]}),
        });
        assert_eq!(error.code, "memory_tag_not_recorded");
        assert_eq!(error.detail["id"], "e1");
        assert_eq!(error.detail["tags_written"], json!(["area"]));
        assert_eq!(error.detail["tags_missing"], json!(["env"]));
        assert!(error.detail["message"]
            .as_str()
            .unwrap()
            .contains("cort memory tag e1 env=prod"));
    }

    #[test]
    fn review_scope_global_is_the_only_scope_spelling() {
        use clap::Parser as _;
        let parsed = super::MemoryArgs::try_parse_from(["review", "--scope", "global"]).unwrap();
        assert!(matches!(
            parsed.action,
            super::MemoryAction::Review {
                scope: Some(ref s),
                ..
            } if s == "global"
        ));
        let parsed = super::MemoryArgs::try_parse_from(["review"]).unwrap();
        assert!(matches!(
            parsed.action,
            super::MemoryAction::Review { scope: None, .. }
        ));
        assert!(super::MemoryArgs::try_parse_from(["review", "--scope", "project"]).is_err());
        assert!(super::MemoryArgs::try_parse_from(["review", "--scope", "everywhere"]).is_err());
    }

    #[test]
    fn globalize_parses_id_claim_and_one_format_only() {
        use clap::Parser as _;
        let parsed = super::MemoryArgs::try_parse_from([
            "globalize",
            "abcdef01",
            "--claim",
            "reshaped",
            "-f",
            "lean",
        ])
        .unwrap();
        assert!(matches!(
            parsed.action,
            super::MemoryAction::Globalize {
                id,
                claim,
                lean,
                ..
            } if id == "abcdef01"
                && claim.as_deref() == Some("reshaped")
                && lean.on()
        ));
        let parsed =
            super::MemoryArgs::try_parse_from(["globalize", "abcdef01", "--lean"]).unwrap();
        assert!(matches!(
            parsed.action,
            super::MemoryAction::Globalize { lean, .. } if lean.on()
        ));
        // `-f` and `--lean` are two spellings of one answer; both at once is a usage error.
        assert!(super::MemoryArgs::try_parse_from([
            "globalize",
            "abcdef01",
            "--lean",
            "-f",
            "json",
        ])
        .is_err());
        assert!(
            super::MemoryArgs::try_parse_from(["globalize", "abcdef01", "-f", "wide"]).is_err()
        );
    }

    #[test]
    fn sleep_status_binds_to_each_item_by_index() {
        let strings = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let items = super::sleep_items(
            &strings(&["a", "b", "c", "d"]),
            &strings(&["done", "handed_over", "abandoned", "unhandled"]),
            &[],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(
            items
                .iter()
                .map(|i| (i.text.as_str(), i.status.as_deref().unwrap()))
                .collect::<Vec<_>>(),
            vec![
                ("a", "done"),
                ("b", "handed_over"),
                ("c", "abandoned"),
                ("d", "unhandled")
            ]
        );
    }

    #[test]
    fn wake_success_usage_rows_exclude_user_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", root.to_str().unwrap()])
            .output()
            .unwrap()
            .status
            .success());
        assert!(std::process::Command::new("git")
            .current_dir(&root)
            .args([
                "remote",
                "add",
                "origin",
                "https://example.test/wake-usage.git"
            ])
            .output()
            .unwrap()
            .status
            .success());
        let previous_memory = std::env::var_os("CORT_MEMORY_DIR");
        let previous_cache = std::env::var_os("CORT_CACHE_DIR");
        std::env::set_var("CORT_MEMORY_DIR", temp.path().join("memory"));
        std::env::set_var("CORT_CACHE_DIR", temp.path());
        let ledger = cort::memory_store::Ledger::with_transport(
            "https://example.test",
            "test",
            Box::new(cort::remote::SqliteTransport::new().unwrap()),
        )
        .unwrap();
        let root_arg = root.to_str().unwrap();
        let probe = "echo secret-probe";
        let hash = cort::probe::Trust::sha8(probe);
        let operations = [
            vec![
                "wake",
                "check",
                "add",
                "secret-name",
                "--probe",
                probe,
                "--expect",
                "secret-probe",
                "--if-missing",
                "secret-missing",
                "--role",
                "secret-role",
                "--root",
                root_arg,
            ],
            vec![
                "wake",
                "check",
                "list",
                "--role",
                "secret-role",
                "--root",
                root_arg,
            ],
            vec!["wake", "trust", &hash, "--root", root_arg],
            vec!["wake", "trust", "all-listed", "--root", root_arg],
            vec![
                "wake",
                "run-checks",
                "--role",
                "secret-role",
                "--root",
                root_arg,
            ],
        ];
        for (args, verb) in
            operations
                .iter()
                .zip(["check-add", "check-list", "trust", "trust", "run-checks"])
        {
            let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut usage = super::usage_from_args(&args);
            let result = super::cmd_wake_with_ledger(&args[1..], &mut usage, Some(&ledger));
            assert!(
                result.is_ok(),
                "{verb}: {:?}",
                result.err().map(|e| e.to_json())
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&usage.args_summary).unwrap(),
                json!({"v": 1, "verb": verb})
            );
            super::finish_record(&usage, "ok", None, 0);
            for secret in [
                "secret-name",
                "secret-probe",
                "secret-missing",
                "secret-role",
                &hash,
            ] {
                assert!(
                    !usage.args_summary.contains(secret),
                    "{}",
                    usage.args_summary
                );
            }
        }
        let db = rusqlite::Connection::open(temp.path().join("usage.db")).unwrap();
        let mut query = db.prepare("SELECT args_summary, status FROM command_log WHERE command = 'wake' ORDER BY rowid").unwrap();
        let rows: Vec<(String, String)> = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 5);
        for ((summary, status), verb) in
            rows.iter()
                .zip(["check-add", "check-list", "trust", "trust", "run-checks"])
        {
            assert_eq!(status, "ok");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(summary).unwrap(),
                json!({"v": 1, "verb": verb})
            );
        }
        for (key, value) in [
            ("CORT_MEMORY_DIR", previous_memory),
            ("CORT_CACHE_DIR", previous_cache),
        ] {
            if let Some(value) = value {
                std::env::set_var(key, value);
            } else {
                std::env::remove_var(key);
            }
        }
    }

    /// A statement the server refused keeps recall's error code and adds the statement under
    /// `detail.detail`; every other remote failure is unchanged.
    #[test]
    fn a_refused_search_statement_is_named_in_the_recall_error() {
        let failure = cort::memory_store::StatementFailure {
            trip: 2,
            statement: Some(10),
            statement_kind: "stage1",
            query: Some(0),
            message: "no such function: row_number".into(),
        };
        let error = super::memory_read_error(LedgerError::RemoteStatement(failure)).to_json();
        assert_eq!(
            error,
            json!({"error":"memory_remote_unavailable","detail":{"remote":"sql",
                "message":"remote: sql","detail":{"trip":2,"statement":10,
                "statement_kind":"stage1","query":0,
                "message":"no such function: row_number"}}})
        );
        let plain = super::memory_read_error(LedgerError::Remote(ErrorKind::Sql)).to_json();
        assert_eq!(
            plain,
            json!({"error":"memory_remote_unavailable","detail":{"remote":"sql",
                "message":"remote: sql"}})
        );
    }

    /// `--keys --lean` reaches the lean text through `render_emit`, not the JSON renderer.
    #[test]
    fn memory_recall_lean_renders_the_lean_text() {
        let payload = json!({
            "ledger_status": "present",
            "queries": [{"query": "deploy", "match_kind": "all", "hits": [{"id": "abc"}]}],
            "hits": [{"key": "deploy-plan", "id": "abc", "recorded_at_utc": "2026-11-16T00:00:00Z"}],
            "next": "cort memory recall \"deploy\" --also \"<the same words in the other language>\"",
        });
        let emit = super::Emit {
            render_command: Some("memory-keys-lean"),
            format: super::Format::Lean,
            payload: payload.clone(),
        };
        let text = super::render_emit(&emit);
        assert_eq!(text, cort::memory_store::render_keys_lean(&payload));
        assert_eq!(
            text,
            "deploy-plan\tabc\t2026-11-16T00:00:00Z\t-\t-\n\
             cort memory recall \"deploy\" --also \"<the same words in the other language>\"\n"
        );
    }

    #[test]
    fn lifecycle_refusals_keep_their_code_and_detail() {
        let error = lifecycle_error(
            "archive",
            LedgerError::Refused {
                code: "memory_lifecycle_not_allowed",
                message: "no".into(),
                detail: json!({"state":"long_term","allowed":["archive"]}),
            },
        );
        assert_eq!(error.code, "memory_lifecycle_not_allowed");
        assert_eq!(error.detail["message"], "no");
        assert_eq!(error.detail["state"], "long_term");
        assert_eq!(error.detail["allowed"], json!(["archive"]));
    }

    #[test]
    fn lifecycle_outcome_unknown_names_the_safe_next_step() {
        let unknown = |verb: &str, key: Option<&str>| {
            lifecycle_error(
                verb,
                LedgerError::OutcomeUnknown {
                    id: "ev".into(),
                    key: key.map(str::to_string),
                    kind: ErrorKind::Timeout,
                },
            )
        };
        let switch = unknown("lifecycle", None);
        assert_eq!(switch.code, "memory_outcome_unknown");
        assert!(switch.detail["message"]
            .as_str()
            .unwrap()
            .contains("lifecycle on|off` is safe"));
        let entry = unknown("archive", Some("aaaaaaa1"));
        assert!(entry.detail["message"]
            .as_str()
            .unwrap()
            .contains("entry aaaaaaa1"));
    }

    #[test]
    fn alias_errors_use_alias_specific_guidance() {
        let cases = [
            (
                LedgerError::Remote(ErrorKind::Timeout),
                "memory_remote_unavailable",
            ),
            (
                LedgerError::NotRecorded {
                    kind: ErrorKind::Timeout,
                },
                "memory_alias_not_recorded",
            ),
            (
                LedgerError::OutcomeUnknown {
                    id: "old".into(),
                    key: None,
                    kind: ErrorKind::Timeout,
                },
                "memory_alias_outcome_unknown",
            ),
            (
                LedgerError::Message("alias is not linked".into()),
                "memory_error",
            ),
            (
                LedgerError::SupersedesMissing {
                    superseded: vec!["id".into()],
                },
                "memory_supersedes_missing",
            ),
        ];
        for (input, code) in cases {
            let error = memory_alias_error(input);
            assert_eq!(error.code, code);
            let message = error.detail["message"].as_str().unwrap();
            for forbidden in ["import-legacy", "recall", "invalid memory outcome"] {
                assert!(!message.contains(forbidden), "{message}");
            }
        }
    }

    #[test]
    fn chain_taken_error_has_key_existing_id_and_guidance() {
        let error = memory_ledger_error(LedgerError::ChainTaken {
            key: "choice".into(),
            existing_id: "abc".into(),
            resolution: false,
        });
        assert_eq!(error.code, "memory_key_taken");
        assert_eq!(
            error.detail,
            json!({"key":"choice", "existing_id":"abc", "message":"another entry for key \"choice\" was recorded first (abc); nothing was written; recall it and ask the user which holds before superseding"})
        );
        let error = memory_ledger_error(LedgerError::ChainTaken {
            key: "choice".into(),
            existing_id: "abc".into(),
            resolution: true,
        });
        let message = error.detail["message"].as_str().unwrap();
        assert!(
            message.contains("tell the user which claim now holds"),
            "{message}"
        );
        assert!(!message.contains("ask the user"), "{message}");
    }

    #[test]
    fn one_missing_supersedes_names_the_id_and_records_nothing() {
        let error = memory_ledger_error(LedgerError::SupersedesMissing {
            superseded: vec!["abc123".into()],
        });
        assert_eq!(error.code, "memory_supersedes_missing");
        assert_eq!(
            error.detail,
            json!({
                "superseded": "abc123",
                "message": "supersedes_missing: abc123 is not in the shared database; nothing was recorded"
            })
        );
    }

    #[test]
    fn several_missing_supersedes_do_not_claim_which_one_is_missing() {
        let error = memory_ledger_error(LedgerError::SupersedesMissing {
            superseded: vec!["a1".into(), "b2".into()],
        });
        assert_eq!(error.code, "memory_supersedes_missing");
        assert_eq!(error.detail["superseded"], json!(["a1", "b2"]));
        assert_eq!(
            error.detail["message"],
            "supersedes_missing: not all of a1, b2 are in the shared database; nothing was recorded"
        );
    }

    /// A `question add` usage row carries the outcome and similar count, and nothing of the
    /// question itself: the payload's text and ids stay out of `args_summary`.
    #[test]
    fn question_add_tags_outcome_and_similar_count_only() {
        let mut row = json!({"v": 1, "verb": "add", "harness_declared": "codex"});
        super::tag_question_add(
            &mut row,
            &json!({"outcome": "added", "question": {"id": "0123456789abcdef", "text": "zebra words"},
                    "similar": [{"id": "aa11bb22ffffffff"}, {"id": "cc33dd44eeeeeeee"}]}),
        );
        assert_eq!(row["outcome"], "added");
        assert_eq!(row["similar_count"], 2);
        let summary = row.to_string();
        for leaked in ["zebra", "0123456789abcdef", "aa11bb22"] {
            assert!(!summary.contains(leaked), "{leaked} leaked into {summary}");
        }

        let mut row = json!({"v": 1, "verb": "add"});
        super::tag_question_add(&mut row, &json!({"outcome": "exists", "questions": []}));
        assert_eq!(row["outcome"], "exists");
        assert_eq!(row["similar_count"], 0);
    }
}
