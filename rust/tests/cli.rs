//! D-42..D-47 — the Rust port kept the case ids (audit F-12).
//! Plus format errors and CORT_CACHE_DIR.

use cort::db::project_id_for;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SAMPLE: &[(&str, &str)] = &[
    (
        "src/helper.ts",
        "export function helper(n: number) { return n * 2; }\n",
    ),
    ("README.md", "# not a source file\n"),
];

fn cort_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cort"))
}

fn make_project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("cort-proj-")
        .tempdir()
        .unwrap();
    for (rel, body) in files {
        let abs = dir.path().join(rel);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&abs, body).unwrap();
    }
    let root = fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_cort(args: &[&str], cwd: &Path, cache: &Path) -> Run {
    let out = Command::new(cort_bin())
        .args(args)
        .current_dir(cwd)
        .env("CORT_CACHE_DIR", cache)
        .output()
        .expect("spawn cort");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn payload(run: &Run) -> Value {
    serde_json::from_str(run.stdout.trim_end()).unwrap_or_else(|e| {
        panic!(
            "json parse failed: {e}; stdout={:?} stderr={:?}",
            run.stdout, run.stderr
        )
    })
}

#[test]
fn memory_source_and_line_must_be_paired() {
    let (_p, cwd, _c, cache) = sandbox();
    for action in ["record", "resolve"] {
        for extra in [vec!["--source", "x"], vec!["--line", "1"]] {
            let mut args = vec!["memory", action, "--key", "k", "--claim", "c"];
            if action == "resolve" {
                args.extend(["--supersedes", "12345678"]);
            }
            args.extend(extra);
            let run = run_cort_env(
                &args,
                &cwd,
                &cache,
                &[("CORT_MEMORY_DIR", cache.to_str().unwrap())],
            );
            assert!(format!("{}{}", run.stdout, run.stderr).contains("required"));
        }
        let mut args = vec!["memory", action, "--key", "k", "--claim", "c"];
        if action == "resolve" {
            args.extend(["--supersedes", "12345678"]);
        }
        let run = run_cort_env(
            &args,
            &cwd,
            &cache,
            &[("CORT_MEMORY_DIR", cache.to_str().unwrap())],
        );
        assert!(
            !format!("{}{}", run.stdout, run.stderr).contains("required"),
            "{} {}",
            run.stdout,
            run.stderr
        );
    }
}

#[test]
fn memory_record_replace_conflicts_with_supersedes_at_parse_time() {
    let (_p, cwd, _c, cache) = sandbox();
    let run = run_cort(
        &[
            "memory",
            "record",
            "--key",
            "k",
            "--claim",
            "c",
            "--source",
            "x",
            "--line",
            "1",
            "--replace",
            "--supersedes",
            "12345678",
        ],
        &cwd,
        &cache,
    );
    assert_ne!(run.code, 0);
    assert!(format!("{}{}", run.stdout, run.stderr).contains("--replace"));
    assert!(format!("{}{}", run.stdout, run.stderr).contains("--supersedes"));
}

fn run_cort_env(args: &[&str], cwd: &Path, cache: &Path, envs: &[(&str, &str)]) -> Run {
    let mut cmd = Command::new(cort_bin());
    cmd.args(args).current_dir(cwd).env("CORT_CACHE_DIR", cache);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn cort");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The newest usage row for a command, with its `args_summary` parsed, read straight out of the db the same
/// way the census reads it.
fn latest_command_row(usage_db: &Path, command: &str) -> Value {
    let conn =
        rusqlite::Connection::open_with_flags(usage_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let summary: String = conn
        .query_row(
            "SELECT args_summary FROM command_log WHERE command = ?1 ORDER BY id DESC LIMIT 1",
            [command],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&summary)
        .unwrap_or_else(|e| panic!("args_summary not json ({e}): {summary}"))
}

#[test]
fn hooks_without_measure_configuration_record_collect_label() {
    use std::io::Write;
    use std::process::Stdio;
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path().join("cache");
    let data = temp.path().join("data");
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&data).unwrap();
    for (hook, payload, outcome) in [
        (
            "hook-refresh",
            json!({"tool_name":"Edit","tool_input":{"file_path":"x.rs"}}),
            None,
        ),
        (
            "hook-suggest",
            json!({"tool_name":"Bash","tool_input":{"command":"rg foo"}}),
            None,
        ),
        // Every readable payload is a fire now; the shape gate that used to reject this one is
        // gone, and the thin trigger still kicks collection from the same exit.
        (
            "hook-suggest",
            json!({"tool_name":"Bash","tool_input":{"command":"ls -la"}}),
            Some("fired"),
        ),
    ] {
        let mut child = Command::new(cort_bin())
            .arg(hook)
            .current_dir(temp.path())
            .env("CORT_CACHE_DIR", &cache)
            .env("CORT_MEMORY_DIR", &data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{hook}");
        assert_eq!(output.stdout, b"{}\n", "{hook}");
        assert!(output.stderr.is_empty(), "{hook}");
        let row = latest_command_row(&cache.join("usage.db"), hook);
        assert_eq!(row["collect"], "not_configured", "{hook} {payload}");
        if let Some(outcome) = outcome {
            assert_eq!(row["hook"], outcome, "{hook} {payload}");
        }
    }
}

fn sandbox() -> (tempfile::TempDir, PathBuf, tempfile::TempDir, PathBuf) {
    let (proj, cwd) = make_project(SAMPLE);
    let cache_dir = tempfile::Builder::new()
        .prefix("cort-cache-")
        .tempdir()
        .unwrap();
    let cache = cache_dir.path().to_path_buf();
    (proj, cwd, cache_dir, cache)
}

/// D-42
#[test]
fn asking_a_command_for_help_explains_it_instead_of_running_it() {
    let (_p, cwd, _c, cache) = sandbox();
    let r = run_cort(&["usage", "--help"], &cwd, &cache);
    assert_eq!(r.code, 0);
    let p = payload(&r);
    assert!(p["commands"]["usage"]
        .as_str()
        .unwrap()
        .starts_with("cort usage"));
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
}

/// The binary answers `--version` itself. Until 2026-09-10 the installer's shim intercepted it and
/// echoed a string baked in at install time, so `install.sh --check` compared its own constant
/// against its own writing and could not fail for the one reason worth catching -- a payload that
/// is not the version the manifest claims.
///
/// Plain text, exactly `cort <crate version> (rust, <short commit>)`, because `--check` reads
/// `head -1` and greps it for the crate version: a JSON first line of `{` is what a stale shim
/// produced on a live machine, and it read as a version mismatch instead of as the stale shim it
/// was. The commit is `build.rs`'s reading, so a machine can say which build it runs.
#[test]
fn the_binary_answers_for_its_own_version_in_the_shape_check_parses() {
    let (_p, cwd, _c, cache) = sandbox();
    for args in [vec!["--version"], vec!["-V"]] {
        let r = run_cort(&args, &cwd, &cache);
        assert_eq!(r.code, 0, "{} stderr={}", args.join(" "), r.stderr);
        let prefix = format!("cort {} (rust, ", env!("CARGO_PKG_VERSION"));
        let commit = r
            .stdout
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(")\n"))
            .expect("version must be one plain line with the crate version");
        let head = commit.strip_suffix("-dirty").unwrap_or(commit);
        assert!(
            commit == "unknown" || (head.len() == 8 && head.bytes().all(|b| b.is_ascii_hexdigit())),
            "invalid version: {}",
            r.stdout
        );
        // Same promise --help makes: asking a binary its version creates nothing.
        assert_eq!(
            fs::read_dir(&cache).unwrap().count(),
            0,
            "{} must not touch the cache",
            args.join(" ")
        );
    }
}

/// The file-reading verbs went on 2026-10-23, the local code index on 2026-12-30.
const REMOVED_VERBS: [&str; 10] = [
    "context",
    "struct",
    "read",
    "recall",
    "index",
    "impact",
    "projects",
    "status",
    "delete",
    "internal-ast-grep",
];

/// D-43
#[test]
fn every_spelling_of_help_reaches_the_same_usage_and_none_of_them_is_an_error() {
    let (_p, cwd, _c, cache) = sandbox();
    for args in [
        vec!["help"],
        vec!["--help"],
        vec!["-h"],
        vec!["usage", "-h"],
        vec!["measure", "--help"],
    ] {
        let r = run_cort(&args, &cwd, &cache);
        assert_eq!(r.code, 0, "{} should exit 0", args.join(" "));
        let p = payload(&r);
        assert_eq!(p["usage"], "cort <command> [options]");
        assert!(p["env"]["CORT_ZONEIN_BOARD_TIMEOUT_MS"]
            .as_str()
            .is_some_and(|text| text.contains("4000") && text.contains("10000")));
        // Removed 2026-10-23 and 2026-12-30; the map must not advertise them.
        for gone in REMOVED_VERBS {
            assert!(p["commands"].get(gone).is_none(), "{gone} is still listed");
        }
        assert_eq!(
            fs::read_dir(&cache).unwrap().count(),
            0,
            "{} must not touch the cache",
            args.join(" ")
        );
    }
}

/// Asking one command for help answers with that command alone, or every verb under a group;
/// words that name nothing fall back to the whole list.
#[test]
fn help_for_one_command_answers_with_that_command_alone() {
    let (_p, cwd, _c, cache) = sandbox();
    let keys = |args: &[&str]| -> Vec<String> {
        let r = run_cort(args, &cwd, &cache);
        assert_eq!(r.code, 0, "{} stderr={}", args.join(" "), r.stderr);
        let mut keys: Vec<String> = payload(&r)["commands"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(keys(&["memory", "record", "--help"]), ["record"]);
    assert_eq!(keys(&["memory", "recall", "some topic", "-h"]), ["recall"]);
    assert_eq!(keys(&["memory", "alias", "add", "--help"]), ["alias add"]);
    assert_eq!(
        keys(&["memory", "alias", "--help"]),
        ["alias", "alias add", "alias list", "alias remove"]
    );
    assert_eq!(keys(&["usage", "7", "--help"]), ["usage"]);
    assert_eq!(keys(&["zoneout", "--help"]), ["zoneout"]);
    assert_eq!(keys(&["afk", "on", "--help"]), ["on"]);
    assert_eq!(
        keys(&["afk", "--help"]),
        ["back-dot", "maybe-back", "off", "on", "status"]
    );
    assert!(keys(&["memory", "nonsense", "--help"]).len() > 5);
    assert!(keys(&["--help"]).len() > 5);
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
}

/// `cort zoneout --help` names the verb's own line in the top-level table.
#[test]
fn zoneout_help_lists_its_fields() {
    let (_p, cwd, _c, cache) = sandbox();
    let r = run_cort(&["zoneout", "--help"], &cwd, &cache);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let help = payload(&r);
    let line = help["commands"]["zoneout"].as_str().unwrap();
    for needle in [
        "cort zoneout",
        "--session",
        "--doing",
        "--next",
        "--promised",
        "--waiting",
        "--clear",
        "--root",
        "-f json|lean",
    ] {
        assert!(line.contains(needle), "{needle} missing from {line}");
    }
    let all = payload(&run_cort(&["--help"], &cwd, &cache));
    assert_eq!(all["commands"]["zoneout"], line);
}

/// `cort afk --help` says `present` only means nobody recorded AFK (§10.3 of the afk design).
#[test]
fn afk_help_says_present_only_means_nobody_recorded_afk() {
    let (_p, cwd, _c, cache) = sandbox();
    let help = payload(&run_cort(&["afk", "--help"], &cwd, &cache));
    assert!(
        help["note"]
            .as_str()
            .unwrap()
            .contains("nobody recorded AFK"),
        "{help}"
    );
    let line = help["commands"]["on"].as_str().unwrap();
    for needle in ["cort afk on", "--quote", "--until", "--note"] {
        assert!(line.contains(needle), "{needle} missing from {line}");
    }
    // The maybe-back child carries its period's away id (fix2 §4).
    let maybe_back = help["commands"]["maybe-back"].as_str().unwrap();
    for needle in ["cort afk maybe-back", "--away-id", "--prompt-sha256"] {
        assert!(
            maybe_back.contains(needle),
            "{needle} missing from {maybe_back}"
        );
    }
    // The back-dot child (#27) carries the same period id, and the long help documents
    // the `.` convention and its opt-out.
    let back_dot = help["commands"]["back-dot"].as_str().unwrap();
    for needle in ["cort afk back-dot", "--away-id", "--prompt-sha256"] {
        assert!(
            back_dot.contains(needle),
            "{needle} missing from {back_dot}"
        );
    }
    for needle in ["exactly `.`", "CORT_AFK_DOT_RETURN=0", "back-dot"] {
        assert!(
            help["note"].as_str().unwrap().contains(needle),
            "{needle} missing from afk help note: {help}"
        );
    }
    let all = payload(&run_cort(&["--help"], &cwd, &cache));
    assert!(all["commands"]["afk"]
        .as_str()
        .unwrap()
        .contains("cort afk"));
}

/// `cort zonein --help` names the verb's own line in the top-level table (#21 §6).
#[test]
fn zonein_help_lists_its_options() {
    let (_p, cwd, _c, cache) = sandbox();
    let r = run_cort(&["zonein", "--help"], &cwd, &cache);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let help = payload(&r);
    let keys: Vec<String> = help["commands"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, vec!["zonein".to_string()]);
    let line = help["commands"]["zonein"].as_str().unwrap();
    for needle in ["cort zonein", "--session", "--root", "-f json|lean"] {
        assert!(line.contains(needle), "{needle} missing from {line}");
    }
    let all = payload(&run_cort(&["--help"], &cwd, &cache));
    assert_eq!(all["commands"]["zonein"], line);
}

/// `memory` has its own verbs and options, none of which fit on the one line the top-level
/// usage gives it, so `cort memory --help` used to answer with the whole top-level usage. The
/// memory usage is rendered from the parser itself, so a verb or option cannot drift out of it.
#[test]
fn memory_help_lists_each_memory_verb_with_its_options() {
    let (_p, cwd, _c, cache) = sandbox();
    for args in [
        vec!["memory", "--help"],
        vec!["memory", "-h"],
        vec!["memory", "help"],
    ] {
        let r = run_cort(&args, &cwd, &cache);
        assert_eq!(r.code, 0, "{} stderr={}", args.join(" "), r.stderr);
        let p = payload(&r);
        assert_eq!(
            p["usage"],
            "cort memory <command> [options]",
            "{}",
            args.join(" ")
        );
        let commands = p["commands"].as_object().unwrap();
        let mut verbs: Vec<&str> = commands.keys().map(String::as_str).collect();
        verbs.sort();
        assert_eq!(
            verbs,
            [
                "alias",
                "alias add",
                "alias list",
                "alias remove",
                "archive",
                "check",
                "configure",
                "drop",
                "globalize",
                "import-config",
                "lifecycle",
                "list",
                "mark-wrong",
                "notes",
                "notes list",
                "notes opt-in",
                "notes opt-out",
                "notes show",
                "notes status",
                "notes upload",
                "parent",
                "promote",
                "recall",
                "record",
                "resolve",
                "restore",
                "review",
                "status",
                "tag",
                "use",
            ]
        );
        assert!(commands["notes upload"]
            .as_str()
            .unwrap()
            .contains("--dry-run"));
        for verb in ["record", "resolve"] {
            assert!(
                commands[verb]
                    .as_str()
                    .unwrap()
                    .contains("[--source <SOURCE> --line <LINE>]"),
                "{verb}: --source and --line must print as one unit: {}",
                commands[verb]
            );
        }
        assert!(commands["alias add"]
            .as_str()
            .unwrap()
            .contains("(--from-remote <FROM_REMOTE> | --from-project <FROM_PROJECT>)"));
        // 2b t2: parent's id-or---none group prints after <ID>, where the grammar puts
        // it; tag's sets and --remove removals and promote's --parent print with the verb.
        assert!(
            commands["parent"]
                .as_str()
                .unwrap()
                .contains("<ID> (<PARENT-ID> | --none)"),
            "parent: {}",
            commands["parent"]
        );
        assert!(
            commands["tag"]
                .as_str()
                .unwrap()
                .contains("--remove <NAME>..."),
            "tag: {}",
            commands["tag"]
        );
        assert!(
            commands["promote"]
                .as_str()
                .unwrap()
                .contains("--parent <ID>"),
            "promote: {}",
            commands["promote"]
        );
        for (verb, synopsis) in commands {
            assert!(
                synopsis
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("cort memory {verb}")),
                "{verb}: {synopsis}"
            );
        }
        assert!(commands["recall"].as_str().unwrap().contains("--harness"));
        assert!(commands["globalize"].as_str().unwrap().contains("--claim"));
        assert!(commands["resolve"]
            .as_str()
            .unwrap()
            .contains("--supersedes"));
        // 2c t8: the shipped note must not still describe review as caller+global or present
        // scores as readings; `use` binds its namespace like the other lifecycle verbs.
        let note = p["note"].as_str().unwrap();
        assert!(
            note.contains("whole system")
                && note.contains("score_basis=unmeasured")
                && note.contains("cort memory use <id8>"),
            "{note}"
        );
        for needle in ["--project", "--scope"] {
            assert!(
                commands["use"].as_str().unwrap().contains(needle),
                "use: {needle} missing: {}",
                commands["use"]
            );
        }
        assert_eq!(
            fs::read_dir(&cache).unwrap().count(),
            0,
            "{} must not touch the cache",
            args.join(" ")
        );
    }
}

/// D-44
#[test]
fn usage_documents_every_command_the_dispatcher_actually_knows() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage = payload(&run_cort(&["--help"], &cwd, &cache));
    let known = payload(&run_cort(&["nope"], &cwd, &cache));
    let mut usage_keys: Vec<String> = usage["commands"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    usage_keys.sort();
    let mut known_keys: Vec<String> = known["detail"]["known"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    known_keys.sort();
    assert_eq!(usage_keys, known_keys);
}

/// D-45
#[test]
fn an_unknown_command_is_still_a_failure_not_usage() {
    let (_p, cwd, _c, cache) = sandbox();
    let r = run_cort(&["nope"], &cwd, &cache);
    assert_eq!(r.code, 1);
    let p = payload(&r);
    assert_eq!(p["error"], "unknown_command");
    assert_eq!(p["detail"]["command"], "nope");
    // The top level still answers with the whole command list (issue #12 kept this and only
    // split argument errors off).
    assert!(p["detail"]["known"]
        .as_array()
        .unwrap()
        .contains(&json!("remind")));
    // Round 2: the top-level detail carries no message, so lean keeps `command=` and the
    // `known=` list (joined with `|`) rather than the bare code.
    let lean = run_cort(&["nope", "--format", "lean"], &cwd, &cache);
    assert_eq!(lean.code, 1);
    assert_eq!(lean.stdout, "", "stdout must stay empty");
    assert_eq!(lean.stderr.lines().count(), 1, "stderr={:?}", lean.stderr);
    assert!(
        lean.stderr
            .starts_with("error: unknown_command command=nope known="),
        "stderr={:?}",
        lean.stderr
    );
    assert!(lean.stderr.contains("remind"), "stderr={:?}", lean.stderr);
}

/// Issue #12: an argument error is `invalid_argument` naming the command path and the argument
/// clap refused, never `unknown_command` with the whole top-level list and a null command.
#[test]
fn an_argument_error_is_invalid_argument_with_the_command_path() {
    let (_p, cwd, _c, cache) = sandbox();
    // `--format` is not a flag of `memory check`; requested as json, the error is the pretty
    // envelope on stdout exactly as before.
    let r = run_cort(&["memory", "check", "--format", "json"], &cwd, &cache);
    assert_eq!(r.code, 1);
    let p = payload(&r);
    assert_eq!(p["error"], "invalid_argument", "stdout={:?}", r.stdout);
    assert_eq!(p["detail"]["command"], "memory check");
    assert_eq!(p["detail"]["argument"], "--format");
    assert!(p["detail"].get("known").is_none(), "stdout={:?}", r.stdout);
    // The JSON answer ends with the same line on stderr, so `2>&1 | tail -1` shows the refusal.
    assert_eq!(
        r.stderr,
        "error: invalid_argument --format: unexpected argument '--format' found\n"
    );
    // Requested as lean, the same refusal is exactly one `error:` line on stderr and nothing
    // on stdout: the JSON envelope under `| tail -1` showed only `}` and read as success.
    let lean = run_cort(&["memory", "check", "--format", "lean"], &cwd, &cache);
    assert_eq!(lean.code, 1);
    assert_eq!(lean.stdout, "", "stdout must stay empty");
    assert_eq!(
        lean.stderr, "error: invalid_argument --format: unexpected argument '--format' found\n",
        "stderr={:?}",
        lean.stderr
    );
}

/// `context`, `struct`, `read` and `recall` were removed on 2026-10-23 (zero invocations in 30 days
/// on both machines). A caller still typing one gets the structured unknown-command error.
#[test]
fn the_removed_verbs_are_unknown_commands() {
    let (_p, cwd, _c, cache) = sandbox();
    for verb in REMOVED_VERBS {
        let r = run_cort(&[verb, "helper"], &cwd, &cache);
        assert_eq!(r.code, 1, "{verb} stdout={}", r.stdout);
        let p = payload(&r);
        assert_eq!(p["error"], "unknown_command", "{verb}");
        assert_eq!(p["detail"]["command"], verb);
    }
}

#[test]
fn unknown_format_is_a_structured_error_and_format_is_case_insensitive() {
    let (_p, cwd, _c, cache) = sandbox();
    let bad = run_cort(&["usage", "-f", "yaml"], &cwd, &cache);
    assert_eq!(bad.code, 1);
    let p = payload(&bad);
    assert_eq!(p["error"], "unknown_format");
    let lean = run_cort(&["usage", "-f", "LEAN"], &cwd, &cache);
    assert_eq!(lean.code, 0, "stderr={}", lean.stderr);
    assert!(lean.stdout.starts_with("# usage"), "{}", lean.stdout);
}

#[test]
fn cort_cache_dir_is_honoured() {
    let (_p, cwd, _c, cache) = sandbox();
    let r = run_cort(&["usage"], &cwd, &cache);
    assert_eq!(r.code, 0);
    assert!(cache.join("usage.db").is_file());
}

/// A call-site search that the rule fires on.
const FIRING_SEARCH: &str = "grep -rn 'helper(' src --include=*.ts";

/// The same spawn as `run_hook_suggest_payload`, with `CORT_SUGGEST` optionally set. The variable
/// used to re-enable the announcement; it is kept in the signature so the test can prove it now
/// changes nothing.
fn run_hook_suggest_with_cort_suggest(suggest: bool, cwd: &Path, cache: &Path) -> Run {
    use std::io::Write;
    use std::process::Stdio;
    let mut cmd = Command::new(cort_bin());
    cmd.arg("hook-suggest")
        .current_dir(cwd)
        .env("CORT_CACHE_DIR", cache)
        // `kick` reads the data dir; never let a hook test reach the real one.
        .env("CORT_MEMORY_DIR", cache.join("data"));
    if suggest {
        cmd.env("CORT_SUGGEST", "1");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cort hook-suggest");
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": FIRING_SEARCH },
    });
    let body = serde_json::to_vec(&payload).unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let out = child.wait_with_output().expect("wait cort hook-suggest");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The thin trigger has no announcement left to switch on, so `CORT_SUGGEST=1` must change
/// nothing. It used to restore the suggestion for the copy-locking tests; that whole vocabulary
/// went with the suggestion, and a variable nothing reads is worth a test that says so -- otherwise
/// the next person to "re-enable" it gets silence and no explanation.
///
/// No index is built on purpose: the fire row is now written before any project state is consulted.
#[test]
fn cort_suggest_no_longer_makes_the_hook_speak() {
    let (_p, cwd, _c, cache) = sandbox();
    for suggest in [false, true] {
        let r = run_hook_suggest_with_cort_suggest(suggest, &cwd, &cache);
        assert_eq!(r.code, 0, "stdout={} stderr={}", r.stdout, r.stderr);
        assert!(
            r.stderr.is_empty(),
            "the hook is silent on stderr too: {}",
            r.stderr
        );
        assert_eq!(
            payload(&r),
            serde_json::json!({}),
            "CORT_SUGGEST={} made the hook speak: {}",
            suggest,
            r.stdout
        );
    }
    let rows = read_hook_rows(&cache.join("usage.db"), "hook-suggest");
    assert_eq!(rows.len(), 2, "one fire, one row each: {rows:?}");
    for row in &rows {
        assert_eq!(row["hook"], "fired", "the fire is still recorded: {row}");
        assert_eq!(row["tool"], "Bash", "the tool is still recorded: {row}");
    }
}

/// Every `fired` row names the project it fired in.
///
/// The live db carried 13,233 hook-suggest rows and not one named a project, which made "did the
/// hook fire in this project" a question only transcripts could answer. The id comes from the directory
/// the hook ran in, canonicalised and hashed.
///
/// The other direction is just as deliberate: a payload that was never read is not attributed. A
/// `no_payload` row keeps `project_id` NULL, because the harness has not said where it is.
#[test]
fn every_fired_row_names_the_project_it_fired_in() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    let canon = fs::canonicalize(&cwd).unwrap();
    let expected = project_id_for(canon.to_str().unwrap());

    let fire = run_hook_suggest_payload(
        serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": FIRING_SEARCH },
            "session_id": "sess-adopt-1",
            "cwd": cwd.to_str().unwrap(),
        }),
        &[],
        &cwd,
        &cache,
    );
    assert_eq!(fire.code, 0, "{} {}", fire.stdout, fire.stderr);
    assert_eq!(
        row_project_id(&usage_db, "fired"),
        expected,
        "a fired row must name the project it fired in"
    );

    // Invalid stdin never gets as far as a harness or a project.
    let raw = run_hook_suggest_raw(b"not json at all", &cwd, &cache);
    assert_eq!(raw.code, 0, "{} {}", raw.stdout, raw.stderr);
    assert_eq!(
        row_project_id(&usage_db, "no_payload"),
        "",
        "an unread payload is not attributed to a project"
    );
}

/// A hook must never panic, and every fire now derives a project from the directory it ran in.
/// A directory name that is not UTF-8 has no project id to give -- the id is a hash of the path
/// string -- so the fire is still recorded and kicked, just without a project.
#[cfg(unix)]
#[test]
fn a_fire_in_a_non_utf8_directory_is_recorded_without_a_project() {
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::tempdir().unwrap();
    let cache = temp.path().join("cache");
    fs::create_dir_all(&cache).unwrap();
    let cwd = temp.path().join(std::ffi::OsStr::from_bytes(b"proj-\xff"));
    if let Err(e) = fs::create_dir_all(&cwd) {
        // APFS refuses names that are not UTF-8 (EILSEQ), so such a directory cannot exist there.
        if cfg!(target_os = "macos") {
            println!("SKIP: this filesystem refuses non-UTF-8 names: {e}");
            return;
        }
        panic!("cannot create the non-UTF-8 directory: {e}");
    }
    let r = run_hook_suggest_payload(
        serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": FIRING_SEARCH },
        }),
        &[],
        &cwd,
        &cache,
    );
    assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
    assert!(
        r.stderr.is_empty(),
        "a hook says nothing on stderr: {}",
        r.stderr
    );
    assert_eq!(r.stdout, "{}\n");
    assert_eq!(
        row_project_id(&cache.join("usage.db"), "fired"),
        "",
        "a path with no UTF-8 spelling has no project id"
    );
}

/// The hook's raw stdin path, for payloads that are not JSON at all.
fn run_hook_suggest_raw(body: &[u8], cwd: &Path, cache: &Path) -> Run {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(cort_bin())
        .arg("hook-suggest")
        .current_dir(cwd)
        .env("CORT_CACHE_DIR", cache)
        // `kick` reads the data dir; never let a hook test reach the real one.
        .env("CORT_MEMORY_DIR", cache.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cort hook-suggest");
    child.stdin.take().unwrap().write_all(body).unwrap();
    let out = child.wait_with_output().expect("wait cort hook-suggest");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The single hook-suggest row of the given outcome, reduced to its `project_id` (empty string
/// when the column is NULL -- the shape this test exists to fail on).
fn row_project_id(usage_db: &Path, outcome: &str) -> String {
    let db = rusqlite::Connection::open(usage_db).expect("open usage.db");
    let mut stmt = db
        .prepare(
            "SELECT project_id FROM command_log
              WHERE command = 'hook-suggest' AND args_summary LIKE ?1",
        )
        .expect("prepare");
    let hits: Vec<Option<String>> = stmt
        .query_map(
            rusqlite::params![format!("%\"hook\":\"{outcome}\"%")],
            |r| r.get(0),
        )
        .expect("query")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(hits.len(), 1, "one {outcome} row expected, got {hits:?}");
    hits.into_iter().next().unwrap().unwrap_or_default()
}

/// Every harness that wires this hook calls one binary and writes to one usage.db, and the mining
/// compares those rows against a single harness's transcripts. A row that cannot say which harness
/// wrote it cannot be counted on either side, and one from a different harness must not be folded
/// in -- it would raise the injection count while every guard still read green.
///
/// The count is taken from the rows themselves, not from a verdict word: what the removed judge
/// concluded about a search was a different question from who fired the hook, and this attribution
/// outlived that vocabulary. The thin trigger writes one row per fire.
#[test]
fn a_usage_row_records_which_harness_fired_the_hook() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    let fire = |extra: &[&str]| {
        run_hook_suggest_payload(
            serde_json::json!({
                "tool_name": "Bash",
                "tool_input": { "command": FIRING_SEARCH },
            }),
            extra,
            &cwd,
            &cache,
        )
    };
    fire(&["--harness", "claude-code"]);
    fire(&["--harness", "grok"]);
    // A fire from a harness the installer never named is not attributed to whichever one it did.
    fire(&[]);

    let rows = read_hook_rows(&usage_db, "hook-suggest");
    assert_eq!(rows.len(), 3, "every fire is exactly one row: {rows:?}");
    assert_eq!(
        rows[0].get("harness").and_then(Value::as_str),
        Some("claude-code"),
        "the fire did not name its own harness: {:?}",
        rows[0]
    );
    assert_eq!(
        rows[1].get("harness").and_then(Value::as_str),
        Some("grok"),
        "a grok fire was folded into claude-code: {:?}",
        rows[1]
    );
    assert_eq!(
        rows[2].get("harness").and_then(Value::as_str),
        Some("unspecified"),
        "a harness-less row was attributed to a real harness instead of `unspecified`: {:?}",
        rows[2]
    );

    // And the row names the machine that produced it -- a figure that cannot say where it came
    // from is not comparable to anything.
    let conn = rusqlite::Connection::open(&usage_db).expect("open usage db");
    let mut stmt = conn
        .prepare(
            "SELECT machine_id, machine_source FROM command_log
              WHERE command = 'hook-suggest' ORDER BY id",
        )
        .expect("prepare");
    let stamps: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(stamps.len(), 3);
    for (id, source) in &stamps {
        assert_eq!(
            id,
            cort::usage::machine_id(),
            "the row names another machine"
        );
        assert_eq!(source, cort::usage::machine_id_source());
    }
}

/// One settings file can be read by more than one harness: Grok loads `~/.claude/settings.json` for
/// Claude Code compatibility, so the entry the installer wired there fires inside Grok carrying
/// `--harness claude-code`. Measured on 2026-09-02: every such fire would have been counted as a
/// Claude Code injection with no Claude transcript to match it. `transcript_path` is the harness
/// naming its own session file, and it settles the question without guessing at the environment.
#[test]
fn the_harness_is_taken_from_the_payload_not_from_the_flag_alone() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    let fire = |transcript: &str| {
        run_hook_suggest_payload(
            serde_json::json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": { "command": FIRING_SEARCH },
                "transcript_path": transcript,
            }),
            &["--harness", "claude-code"],
            &cwd,
            &cache,
        )
    };

    // Wired as claude-code, but the transcript says the process running it is Grok.
    fire("/home/u/.grok/sessions/x/updates.jsonl");
    // A transcript path naming nothing we recognise leaves the declared value standing: a declared
    // harness is still better than none.
    fire("/var/tmp/somewhere/else.jsonl");
    // Codex sends Claude Code's payload byte for byte; only its transcript says who it is.
    fire("/home/u/.codex/sessions/2026/10/25/rollout-x.jsonl");

    let rows = read_hook_rows(&usage_db, "hook-suggest");
    assert_eq!(rows.len(), 3, "one fire, one row: {rows:?}");
    assert_eq!(
        rows[0].get("harness").and_then(Value::as_str),
        Some("grok"),
        "a Grok fire was credited to claude-code: {:?}",
        rows[0]
    );
    assert_eq!(
        rows[1].get("harness").and_then(Value::as_str),
        Some("claude-code"),
        "an unrecognised transcript path discarded the declared harness: {:?}",
        rows[1]
    );
    assert_eq!(
        rows[2].get("harness").and_then(Value::as_str),
        Some("codex"),
        "a Codex fire was credited to claude-code: {:?}",
        rows[2]
    );
}

/// Field NAMES are stable vocabulary; payload content never enters the log. The row is counted
/// whatever the hook concluded about the call, so this holds for any tool and any outcome.
#[test]
fn payload_content_never_enters_the_hook_row() {
    let (_p, cwd, _c, cache) = sandbox();
    let run = run_hook_suggest_payload(
        serde_json::json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Read",
            "tool_input": { "file_path": "/tmp/secret-notes.md" },
            "cwd": cwd.to_str().unwrap(),
            "session_id": "fp1",
        }),
        &[],
        &cwd,
        &cache,
    );
    assert_eq!(run.code, 0);
    let rows = read_hook_rows(&cache.join("usage.db"), "hook-suggest");
    assert_eq!(rows.len(), 1, "one fire, one row: {rows:?}");
    let summary = rows[0].to_string();
    assert!(
        !summary.contains("secret"),
        "payload content must stay out of the log: {summary}"
    );
}

/// Send a raw payload rather than a shell command, so a structured tool call can be tested the way
/// the harness actually sends one.
fn run_hook_suggest_payload(
    payload: serde_json::Value,
    extra: &[&str],
    cwd: &Path,
    cache: &Path,
) -> Run {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(cort_bin())
        .arg("hook-suggest")
        .args(extra)
        .current_dir(cwd)
        .env("CORT_CACHE_DIR", cache)
        // `kick` reads the data dir; never let a hook test reach the real one.
        .env("CORT_MEMORY_DIR", cache.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cort hook-suggest");
    let body = serde_json::to_vec(&payload).unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let out = child.wait_with_output().expect("wait cort hook-suggest");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The same disk, through the hook that must never say anything.
#[test]
#[cfg(unix)]
fn hook_refresh_stays_silent_when_the_cache_is_unwritable() {
    use std::os::unix::fs::PermissionsExt;

    let d = tempfile::Builder::new()
        .prefix("cort-ro-hook-")
        .tempdir()
        .unwrap();
    let readonly = d.path().join("readonly");
    std::fs::create_dir(&readonly).unwrap();
    let cache = readonly.join("nested");
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500)).unwrap();

    let r = run_hook_refresh(d.path(), &cache);
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(r.code, 0, "stderr={}", r.stderr);
    assert!(!r.stderr.contains("panicked"), "stderr={}", r.stderr);
}

/// `hook-refresh` with an edit payload on stdin, which is all the harness ever sends it.
fn run_hook_refresh(cwd: &Path, cache: &Path) -> Run {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(cort_bin())
        .arg("hook-refresh")
        .current_dir(cwd)
        .env("CORT_CACHE_DIR", cache)
        // `kick` reads the data dir; never let a hook test reach the real one.
        .env("CORT_MEMORY_DIR", cache.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cort hook-refresh");
    let body = serde_json::to_vec(
        &serde_json::json!({ "tool_name": "Edit", "tool_input": { "file_path": "x.rs" } }),
    )
    .unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let out = child.wait_with_output().expect("wait cort hook-refresh");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

// ── hook-install: which file a format defaults to ──────────────────────────────

/// `hook-install` with the three harness homes pointed at a sandbox, so a test never reads or
/// writes the developer's own `~/.claude`, `~/.codex` or `~/.kimi-code`.
fn run_hook_install(args: &[&str], home: &Path) -> Run {
    let out = Command::new(cort_bin())
        .arg("hook-install")
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("CLAUDE_SKILL_HOME", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("KIMI_CODE_HOME", home.join(".kimi-code"))
        .output()
        .expect("spawn cort hook-install");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Without `--settings`, the file follows `--format` -- and nothing else.
///
/// The path used to be resolved before the format was read, so every `--settings`-less call landed
/// on Claude Code's `settings.json` and was then parsed as whichever dialect `--format` named.
/// `--status --format kimi` therefore answered `wired: false` on a machine where the Kimi entry was
/// wired and firing: the same false negative as `docs/2026-09-02-hook-wiring-correction.md`, by a
/// different route. `install.sh` always passes `--settings`, which is why nothing caught it.
#[test]
fn each_format_resolves_its_own_settings_file_when_settings_is_not_given() {
    let home = tempfile::Builder::new()
        .prefix("cort-hook-home-")
        .tempdir()
        .unwrap();
    let h = home.path();
    let cases = [
        (vec![], ".claude/settings.json"),
        (vec!["--format", "codex"], ".codex/config.toml"),
        (vec!["--format", "kimi"], ".kimi-code/config.toml"),
    ];

    for (fmt, rel) in &cases {
        let expected = h.join(rel);
        let mut install = fmt.clone();
        install.extend_from_slice(&["--command", "/bin/cort hook-suggest"]);
        let r = run_hook_install(&install, h);
        assert_eq!(r.code, 0, "install {fmt:?}: {}", r.stderr);
        assert_eq!(
            payload(&r)["settings"].as_str(),
            Some(expected.to_string_lossy().as_ref()),
            "install {fmt:?} wrote the wrong file"
        );
        assert!(expected.exists(), "install {fmt:?} created no {rel}");

        let mut status = fmt.clone();
        status.push("--status");
        let s = run_hook_install(&status, h);
        assert_eq!(s.code, 0, "status {fmt:?}: {}", s.stderr);
        let p = payload(&s);
        assert_eq!(
            p["settings"].as_str(),
            Some(expected.to_string_lossy().as_ref()),
            "status {fmt:?} read the wrong file"
        );
        assert_eq!(
            p["wired"].as_bool(),
            Some(true),
            "status {fmt:?} could not see the entry it had just written"
        );
    }

    // Each install landed in its own file rather than three times in one: the bug's other half.
    for (_, rel) in &cases {
        let body = fs::read_to_string(h.join(rel)).unwrap();
        assert_eq!(
            body.matches("hook-suggest").count(),
            1,
            "{rel} holds more than one entry"
        );
    }
}

/// `--settings` still wins, and with it the extension still picks the dialect for the two files
/// that are not Kimi's -- the rule `install.sh` has always relied on.
#[test]
fn an_explicit_settings_path_still_overrides_the_format_default() {
    let home = tempfile::Builder::new()
        .prefix("cort-hook-home-")
        .tempdir()
        .unwrap();
    let h = home.path();
    let elsewhere = h.join("elsewhere/config.toml");

    let r = run_hook_install(
        &[
            "--format",
            "kimi",
            "--settings",
            elsewhere.to_str().unwrap(),
            "--command",
            "/bin/cort hook-suggest",
        ],
        h,
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(elsewhere.exists(), "explicit path was not written");
    assert!(
        !h.join(".kimi-code/config.toml").exists(),
        "the format's default file was written despite an explicit --settings"
    );
}

/// `hook-refresh` with a `--harness` on its command line, which is what the installer wires.
fn run_hook_refresh_with(
    extra: &[&str],
    payload: serde_json::Value,
    cwd: &Path,
    cache: &Path,
) -> Run {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(cort_bin())
        .arg("hook-refresh")
        .args(extra)
        .current_dir(cwd)
        .env("CORT_CACHE_DIR", cache)
        // `kick` reads the data dir; never let a hook test reach the real one.
        .env("CORT_MEMORY_DIR", cache.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cort hook-refresh");
    let body = serde_json::to_vec(&payload).unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let out = child.wait_with_output().expect("wait cort hook-refresh");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn edit_payload(transcript: Option<&str>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/helper.ts" },
    });
    if let Some(t) = transcript {
        v["transcript_path"] = serde_json::json!(t);
    }
    v
}

/// A post-event row has to say which harness wrote it, for the same reason the pre-event one does.
///
/// Six entries ship -- three harnesses times two events -- and they all call this one binary and
/// write to one database. `hook-refresh` was discarding its whole argument list (`_args`) and
/// writing a bare `outcome=…` summary, so every reindex was an anonymous, non-JSON row: with three
/// harnesses wired, "is Kimi's post-hook firing at all?" had no answer in the data. That is
/// `f3cb567f`'s defect surviving on the event it was never carried across to.
#[test]
fn a_refresh_row_says_which_harness_wrote_it_and_is_never_summed_with_the_suggest_rows() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    let refresh = |h: Option<&str>| match h {
        Some(h) => {
            cort::usage::outcomes_of_hook_at(&usage_db, "hook-refresh", 0, None, Some(h)).unwrap()
        }
        None => cort::usage::outcomes_of_hook_at(&usage_db, "hook-refresh", 0, None, None).unwrap(),
    };

    let r = run_hook_refresh_with(
        &["--harness", "kimi-code"],
        edit_payload(None),
        &cwd,
        &cache,
    );
    assert_eq!(r.code, 0, "the refresh hook must exit 0 whatever happens");
    let mine = refresh(Some("kimi-code"));
    let attributed: i64 = mine.values().filter_map(Value::as_i64).sum::<i64>()
        - mine.get("unspecified").and_then(Value::as_i64).unwrap_or(0)
        - mine
            .get("other_harness")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    assert!(
        attributed >= 1,
        "the kimi refresh was not attributed: {mine:?}"
    );

    // Another harness's fire is visible but held apart, never folded into kimi's.
    run_hook_refresh_with(&["--harness", "codex"], edit_payload(None), &cwd, &cache);
    assert_eq!(
        refresh(Some("kimi-code"))
            .get("other_harness")
            .and_then(Value::as_i64),
        Some(1),
        "a codex refresh was not held apart from kimi's"
    );

    // No `--harness` at all is `unspecified`, not whichever harness was wired first.
    run_hook_refresh_with(&[], edit_payload(None), &cwd, &cache);
    assert_eq!(
        refresh(Some("kimi-code"))
            .get("unspecified")
            .and_then(Value::as_i64),
        Some(1),
        "a harness-less refresh row was attributed anyway"
    );

    // The transcript outranks the flag here too: Grok runs the entry installed as `claude-code`.
    run_hook_refresh_with(
        &["--harness", "claude-code"],
        edit_payload(Some("/home/u/.grok/sessions/s.jsonl")),
        &cwd,
        &cache,
    );
    assert_eq!(
        refresh(Some("grok"))
            .values()
            .filter_map(Value::as_i64)
            .sum::<i64>()
            - refresh(Some("grok"))
                .get("other_harness")
                .and_then(Value::as_i64)
                .unwrap_or(0)
            - refresh(Some("grok"))
                .get("unspecified")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        1,
        "a grok refresh was recorded as claude-code"
    );

    // The two events are never summed: the suggest funnel saw none of these four rows.
    let suggest = cort::usage::hook_outcomes_at(&usage_db, 0, None, None).unwrap();
    assert!(
        suggest.values().filter_map(Value::as_i64).sum::<i64>() == 0,
        "refresh rows leaked into the suggestion funnel: {suggest:?}"
    );
    assert_eq!(
        refresh(None)
            .values()
            .filter_map(Value::as_i64)
            .sum::<i64>(),
        4,
        "the four refresh fires are not all readable: {:?}",
        refresh(None)
    );
}

/// The row says which model answered, not just which harness ran.
///
/// A router launches the real Claude Code against another vendor's endpoint: same binary, same
/// `settings.json`, same `~/.claude/projects`, so `harness_of` correctly answers `claude-code` and
/// nothing downstream can tell the two apart. On this machine that is not hypothetical -- the local
/// Claude Code corpus held ~2,167 assistant messages from `glm-5.*`, `stealth/ox-alpha`,
/// `muse-spark-1.2-contributor`, `deepseek-v4-flash`, `k3` and `qwen3.5:4b` against ~5,072
/// Anthropic ones on 2026-09-03. Every behavioural number this repo quotes is a claim about the
/// model, so a corpus that cannot name it cannot support the claim. The payload has always carried
/// `model`; nothing read it.
#[test]
fn a_hook_row_names_the_model_that_answered_and_never_invents_one() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    // A router session: the harness is genuinely claude-code, the model is not Anthropic's.
    let mut routed = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "routed",
        "transcript_path": "/home/u/.claude/projects/p/s.jsonl",
        "tool_name": "Bash",
        "tool_input": { "command": FIRING_SEARCH },
    });
    routed["model"] = serde_json::json!("glm-5.3");
    let r = run_hook_suggest_payload(routed, &["--harness", "claude-code"], &cwd, &cache);
    assert_eq!(r.code, 0);

    let rows = read_hook_rows(&usage_db, "hook-suggest");
    let last = rows.last().expect("a row was written");
    assert_eq!(
        last.get("harness").and_then(Value::as_str),
        Some("claude-code"),
        "the harness really is claude-code -- that was never the ambiguous part"
    );
    assert_eq!(
        last.get("model").and_then(Value::as_str),
        Some("glm-5.3"),
        "the model the payload named was dropped: {last}"
    );
    // v6 is the thin trigger: `symbol`/`why`/`demand` belong to v≤5 rows, and a fire row now
    // carries `tool` instead.
    assert_eq!(last.get("v").and_then(Value::as_i64), Some(6));

    // A payload with no model gets no model. Absence is visible; a wrong name would not be.
    let bare = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "bare",
        "tool_name": "Bash",
        "tool_input": { "command": FIRING_SEARCH },
    });
    run_hook_suggest_payload(bare, &["--harness", "claude-code"], &cwd, &cache);
    let rows = read_hook_rows(&usage_db, "hook-suggest");
    let last = rows.last().expect("a second row was written");
    assert!(
        last.get("model").is_none(),
        "a model was invented for a payload that named none: {last}"
    );
}

/// Every `args_summary` this command wrote, parsed, oldest first.
fn read_hook_rows(usage_db: &Path, command: &str) -> Vec<Value> {
    let conn =
        rusqlite::Connection::open_with_flags(usage_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open usage db");
    let mut stmt = conn
        .prepare("SELECT args_summary FROM command_log WHERE command = ?1 ORDER BY id")
        .expect("prepare");
    let rows: Vec<String> = stmt
        .query_map([command], |r| r.get::<_, String>(0))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();
    rows.iter()
        .filter_map(|r| serde_json::from_str::<Value>(r).ok())
        .collect()
}

/// The model breakdown is a second lens, never a split of the first.
///
/// "How often did the hook intercept on Claude Code" is a real question with one answer, and it
/// does not stop being one because a router put several models behind that harness. So the harness
/// total is computed without reference to `model` and must be identical whether the rows carry one
/// model, five, or none -- the tempting mistake is to make every figure conditional on a dimension
/// only some rows have, which would leave the primary number unquotable the moment a v1 row appears.
#[test]
fn a_model_breakdown_never_splits_the_harness_total() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    let fire = |model: Option<&str>| {
        let mut p = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s",
            "transcript_path": "/home/u/.claude/projects/p/s.jsonl",
            "tool_name": "Bash",
            "tool_input": { "command": FIRING_SEARCH },
        });
        if let Some(m) = model {
            p["model"] = serde_json::json!(m);
        }
        run_hook_suggest_payload(p, &["--harness", "claude-code"], &cwd, &cache);
    };

    fire(Some("claude-opus-5"));
    fire(Some("glm-5.3"));
    fire(Some("glm-5.3"));
    fire(None); // the harness named no model

    // The primary number is the row count, and it never mentions `model`: one fire is one row
    // however many models sat behind the harness. Exactly one row per fire.
    let conn = rusqlite::Connection::open(&usage_db).expect("open usage db");
    let fired: i64 = conn
        .query_row(
            "SELECT count(*) FROM command_log WHERE command = 'hook-suggest'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fired, 4, "the harness total must count every fire");
    let rows = read_hook_rows(&usage_db, "hook-suggest");
    let for_harness = rows
        .iter()
        .filter(|r| r.get("harness").and_then(Value::as_str) == Some("claude-code"))
        .count();
    assert_eq!(
        for_harness, 4,
        "every row must name the harness that fired it: {rows:?}"
    );

    let models =
        cort::usage::hook_models_at(&usage_db, "hook-suggest", 0, Some("claude-code")).unwrap();
    assert_eq!(models.get("claude-opus-5").and_then(Value::as_i64), Some(1));
    assert_eq!(models.get("glm-5.3").and_then(Value::as_i64), Some(2));
    assert_eq!(
        models.get("unreported").and_then(Value::as_i64),
        Some(1),
        "a payload that named no model is `unreported`, not folded into a model that did"
    );

    // The two lenses see the same rows: the breakdown sums to the total, and neither is derived
    // from the other.
    let model_sum: i64 = models.values().filter_map(Value::as_i64).sum();
    assert_eq!(
        model_sum, fired,
        "the breakdown and the total disagree about how many rows exist: {models:?} vs {fired}"
    );

    // A different harness's rows are not in this harness's breakdown.
    assert!(
        cort::usage::hook_models_at(&usage_db, "hook-suggest", 0, Some("codex"))
            .unwrap()
            .is_empty(),
        "codex has fired nothing here"
    );
}

/// `--all` speaks one line per entry, and no field is ever empty.
///
/// Tab is an IFS *whitespace* character, so `read` collapses a run of tabs into one delimiter and
/// silently drops the empty field between them: `a\t\tb` arrives as two fields, not three. The
/// first version of this format left `detail` empty when there was no trust to report, so the
/// installer read `command` into `detail` on Claude Code and Kimi and got it right on Codex --
/// wrong on four of six entries and green on the two that happened to carry a value. The rule is
/// therefore "never emit an empty field", not "be careful in bash".
#[test]
fn the_lean_hook_report_has_six_non_empty_fields_on_every_line() {
    let home = tempfile::Builder::new()
        .prefix("cort-hook-lean-")
        .tempdir()
        .unwrap();
    let h = home.path();
    let run = |args: &[&str]| -> Run {
        let out = Command::new(cort_bin())
            .arg("hook-install")
            .args(args)
            .current_dir(h)
            .env("HOME", h)
            .env("CLAUDE_SKILL_HOME", h.join(".claude"))
            .env("CODEX_HOME", h.join(".codex"))
            .env("KIMI_CODE_HOME", h.join(".kimi-code"))
            .output()
            .expect("spawn");
        Run {
            code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    };

    let r = run(&["--all", "--lean", "--command-prefix", "/bin/cort"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let lines: Vec<&str> = r.stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines.len(),
        16,
        "claude-code 8 events, codex 5 (remind and wake, no snap/sleep), kimi 3: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.split('\t').nth(1) == Some("prompt"))
            .map(|l| l.split('\t').next().unwrap())
            .collect::<Vec<_>>(),
        vec!["claude-code", "codex"],
        "Claude Code and Codex wire the prompt reminder: {lines:?}"
    );
    for l in &lines {
        let f: Vec<&str> = l.split('\t').collect();
        assert_eq!(f.len(), 6, "expected six fields, got {}: {l:?}", f.len());
        for (i, v) in f.iter().enumerate() {
            assert!(
                !v.is_empty(),
                "field {i} is empty, which `read` would drop: {l:?}"
            );
        }
    }

    // The command names what the caller asked for, never this test binary -- the installed layout
    // puts a shim in front of the real executable and the wired command has to name the shim.
    for l in &lines {
        let command = l.split('\t').nth(5).unwrap();
        assert!(
            command.starts_with("/bin/cort "),
            "--command-prefix was not honoured: {command:?}"
        );
        assert!(
            command.contains("--harness "),
            "the entry must carry the harness it was wired for: {command:?}"
        );
    }

    // Round-trips: status sees exactly what install wrote, and each harness kept its own file.
    let s = run(&["--all", "--status", "--lean"]);
    let files: Vec<&str> = s
        .stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').nth(3).unwrap())
        .collect();
    assert_eq!(files.len(), 16);
    // Which harness gets which wake event: claude-code all three, codex wake only, kimi none.
    let events_of = |harness: &str| -> Vec<String> {
        s.stdout
            .lines()
            .filter(|l| l.split('\t').next() == Some(harness))
            .map(|l| l.split('\t').nth(1).unwrap().to_string())
            .filter(|e| matches!(e.as_str(), "wake" | "snap" | "sleep"))
            .collect()
    };
    assert_eq!(events_of("claude-code"), ["wake", "snap", "sleep"]);
    assert_eq!(events_of("codex"), ["wake"]);
    assert!(events_of("kimi-code").is_empty());
    assert_eq!(
        s.stdout
            .lines()
            .filter(|l| l.split('\t').nth(1) == Some("prompt"))
            .map(|l| l.split('\t').next().unwrap())
            .collect::<Vec<_>>(),
        vec!["claude-code", "codex"],
        "--status lists the prompt event for claude-code and codex"
    );
    assert_eq!(
        s.stdout
            .lines()
            .filter(|l| l.starts_with("claude-code\tsession\t"))
            .count(),
        1
    );
    assert_eq!(
        s.stdout
            .lines()
            .filter(|l| l.starts_with("codex\tsession\t"))
            .count(),
        1
    );
    assert!(s
        .stdout
        .lines()
        .any(|l| l.starts_with("kimi-code\tsession\t")));
    for l in s.stdout.lines().filter(|l| !l.is_empty()) {
        assert_eq!(l.split('\t').nth(2), Some("wired"), "not wired: {l}");
    }
    assert_eq!(
        files.iter().collect::<std::collections::HashSet<_>>().len(),
        3,
        "sixteen entries across three files: {files:?}"
    );
    let removed = run(&["--all", "--remove", "--lean"]);
    assert_eq!(removed.code, 0, "{}", removed.stderr);
    let removed_rows: Vec<&str> = removed.stdout.lines().collect();
    assert_eq!(removed_rows.len(), 16);
    assert_eq!(
        removed_rows
            .iter()
            .filter(|l| l.starts_with("claude-code\tsession\t"))
            .count(),
        1
    );
    let after = run(&["--all", "--status", "--lean"]);
    assert!(after
        .stdout
        .lines()
        .all(|l| l.split('\t').nth(2) == Some("not_wired")));
    // And `--all` needs to be told which binary to name; defaulting to this one would wire the
    // executable behind the installer's shim.
    let missing = run(&["--all", "--lean"]);
    assert_ne!(
        missing.code, 0,
        "--all without --command-prefix must refuse"
    );
    assert!(
        missing.stdout.contains("command-prefix") || missing.stderr.contains("command-prefix"),
        "the refusal must name the missing flag: {} {}",
        missing.stdout,
        missing.stderr
    );
}

// --- The Codex sidecar sweep as `hook-install --all` runs it -------------------------------------
//
// `~/.codex/hooks.json` is the external-agent import-sync's copy of `~/.claude/settings.json`'s
// hooks table, and current Codex loads it — so an install that only managed `config.toml` left a
// double-firing second hook in place. These tests seed that copy in a temp `CODEX_HOME` and pin
// three contracts: the lean TSV gains no column for any of it (install.sh reads it per field),
// the JSON report carries the sweep, and `--remove` takes ours out of the sidecar without taking
// the user's imported entries.
//
// `CORT_CODEX_RUNNING=0` makes the desktop-app gate deterministic — the sweep refuses to mutate
// while Codex is open, and on a developer machine it is always open.

/// The import copy: one cort entry per event (as `settings.json` carries them, wrong harness flag
/// and all) plus a foreign iterm2 group, and an event with no cort entry at all.
fn sidecar_seed_hooks() -> Value {
    json!({
        "hooks": {
            "PreToolUse": [
                {"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "/bin/cort hook-suggest --harness claude-code", "timeout": 5}
                ]},
                {"hooks": [{"type": "command", "command": "/Users/x/.config/iterm2/cc-status"}]}
            ],
            "PostToolUse": [
                {"matcher": "Bash|Edit|Write|MultiEdit|NotebookEdit", "hooks": [
                    {"type": "command", "command": "/bin/cort hook-refresh --harness claude-code", "timeout": 5}
                ]},
                {"hooks": [{"type": "command", "command": "/Users/x/.config/iterm2/cc-status"}]}
            ],
            "SessionStart": [
                {"hooks": [{"type": "command", "command": "/Users/x/.config/iterm2/cc-status"}]},
                {"hooks": [{"type": "command", "command": "/bin/cort hook-recall --harness claude-code", "timeout": 15}]},
                {"hooks": [{"type": "command", "command": "/bin/cort hook-wake --harness claude-code", "timeout": 15}]}
            ],
            "UserPromptSubmit": [
                {"hooks": [{"type": "command", "command": "/bin/cort hook-remind --harness claude-code", "timeout": 5}]}
            ],
            "PreCompact": [
                {"hooks": [{"type": "command", "command": "/bin/cort hook-snap --harness claude-code", "timeout": 5}]},
                {"hooks": [{"type": "command", "command": "/Users/x/.config/iterm2/cc-status"}]}
            ],
            "SessionEnd": [
                {"hooks": [{"type": "command", "command": "/bin/cort hook-sleep --harness claude-code", "timeout": 5}]},
                {"hooks": [{"type": "command", "command": "/Users/x/.config/iterm2/cc-status"}]}
            ],
            "PostCompact": [
                {"matcher": "manual", "hooks": [{"type": "command", "command": "/bin/cort hook-continue --harness claude-code", "timeout": 5, "asyncRewake": true}]}
            ],
            "Stop": [
                {"hooks": [{"type": "command", "command": "/Users/x/.config/iterm2/cc-status"}]}
            ]
        }
    })
}

fn seed_sidecar(home: &Path) {
    let claude = home.join(".claude").join("settings.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    // The live source the copy signature is checked against: same table.
    let live: Value = json!({"model": "x"});
    let mut root = live.clone();
    root["hooks"] = sidecar_seed_hooks()["hooks"].clone();
    fs::write(&claude, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    let codex = home.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(
        codex.join("hooks.json"),
        serde_json::to_string_pretty(&sidecar_seed_hooks()).unwrap(),
    )
    .unwrap();
}

fn run_hook_install_with_env(args: &[&str], home: &Path, env: &[(&str, &str)]) -> Run {
    let mut cmd = Command::new(cort_bin());
    cmd.arg("hook-install")
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("CLAUDE_SKILL_HOME", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("KIMI_CODE_HOME", home.join(".kimi-code"));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn cort hook-install");
    Run {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn the_lean_report_gains_no_column_for_the_sidecar_sweep() {
    let home = tempfile::Builder::new()
        .prefix("cort-hook-sidecar-lean-")
        .tempdir()
        .unwrap();
    let h = home.path();
    seed_sidecar(h);

    let r = run_hook_install_with_env(
        &["--all", "--lean", "--command-prefix", "/bin/cort"],
        h,
        &[("CORT_CODEX_RUNNING", "0")],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let lines: Vec<&str> = r.stdout.lines().filter(|l| !l.is_empty()).collect();
    let expected = cort::settings::HOOK_HARNESSES
        .iter()
        .map(|h| cort::settings::events_for(h).len())
        .sum::<usize>();
    assert_eq!(
        lines.len(),
        expected,
        "the TSV is the wired hook entries, no more: {lines:?}"
    );
    for l in &lines {
        let f: Vec<&str> = l.split('\t').collect();
        assert_eq!(f.len(), 6, "no sweep column may appear: {l:?}");
        assert!(f.iter().all(|v| !v.is_empty()), "no empty field: {l:?}");
    }

    // And the sweep itself ran: the sidecar is empty of hooks, its non-hooks keys intact.
    let sidecar: Value =
        serde_json::from_str(&fs::read_to_string(h.join(".codex").join("hooks.json")).unwrap())
            .unwrap();
    assert!(sidecar.get("hooks").is_none(), "{sidecar}");
}

#[test]
fn the_json_report_carries_the_sidecar_sweep() {
    let home = tempfile::Builder::new()
        .prefix("cort-hook-sidecar-json-")
        .tempdir()
        .unwrap();
    let h = home.path();
    seed_sidecar(h);

    let r = run_hook_install_with_env(
        &["--all", "--command-prefix", "/bin/cort"],
        h,
        &[("CORT_CODEX_RUNNING", "0")],
    );
    assert_eq!(r.code, 0, "{}", r.stderr);
    let payload: Value = serde_json::from_str(&r.stdout).unwrap();
    let sweep = payload
        .get("codex_sidecar")
        .unwrap_or_else(|| panic!("no codex_sidecar in: {}", r.stdout));
    assert_eq!(sweep["mode"].as_str(), Some("install"));
    assert_eq!(sweep["codex_running"].as_bool(), Some(false));
    assert_eq!(
        sweep["import_sync"]["was"].as_bool(),
        None,
        "no config.toml on this machine, so no flag to read"
    );
    let f = &sweep["files"][0];
    assert_eq!(f["ours_removed"].as_u64(), Some(8));
    assert_eq!(f["foreign_removed"].as_u64(), Some(6));
    assert_eq!(f["foreign_all_copies"].as_bool(), Some(true));
    assert_eq!(f["change"].as_str(), Some("removed"));
}

#[test]
fn all_remove_sweeps_ours_from_the_sidecars_and_leaves_the_imports() {
    let home = tempfile::Builder::new()
        .prefix("cort-hook-sidecar-rm-")
        .tempdir()
        .unwrap();
    let h = home.path();
    seed_sidecar(h);
    // Install first so there is something to uninstall.
    let inst = run_hook_install_with_env(
        &["--all", "--command-prefix", "/bin/cort"],
        h,
        &[("CORT_CODEX_RUNNING", "0")],
    );
    assert_eq!(inst.code, 0, "{}", inst.stderr);
    // Install already swept the copy away; the sync would put it back, so that is exactly the
    // state the uninstall has to be able to clean: seed it again.
    seed_sidecar(h);

    let r = run_hook_install_with_env(&["--all", "--remove"], h, &[("CORT_CODEX_RUNNING", "0")]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let payload: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(payload["codex_sidecar"]["mode"].as_str(), Some("uninstall"));
    assert_eq!(
        payload["codex_sidecar"]["files"][0]["ours_removed"].as_u64(),
        Some(8),
        "{}",
        r.stdout
    );

    let sidecar: Value =
        serde_json::from_str(&fs::read_to_string(h.join(".codex").join("hooks.json")).unwrap())
            .unwrap();
    let hooks = sidecar["hooks"].as_object().unwrap();
    let rendered = serde_json::to_string(&hooks).unwrap();
    assert!(
        !rendered.contains("cort "),
        "no cort entry survives uninstall: {rendered}"
    );
    assert!(
        rendered.contains("cc-status"),
        "the user's imported iterm2 hooks are not uninstall's to take: {rendered}"
    );
    // Every event ours can live under is swept, wake and recall told apart by subcommand, and
    // the other owners' entries beside them stay: three cc-status copies, one per event they
    // share a key with (SessionStart, PreCompact, SessionEnd), plus the two tool events.
    for gone in [
        "hook-recall",
        "hook-wake",
        "hook-snap",
        "hook-sleep",
        "hook-continue",
        "hook-remind",
    ] {
        assert!(!rendered.contains(gone), "{gone} survived: {rendered}");
    }
    for key in ["SessionStart", "PreCompact", "SessionEnd"] {
        assert_eq!(
            hooks[key].as_array().map(Vec::len),
            Some(1),
            "{key} keeps only the foreign group: {rendered}"
        );
    }
}
/// The structural fix for a funnel that does not sum: the outcome vocabulary is a constant in the
/// library, the census is the tool's own partition, and this test drives every branch the thin
/// trigger has through the real binary and holds all three against each other.
///
/// There are only two branches left. `no_payload` is stdin that was not a payload this hook could
/// read (invalid JSON, or a missing or null `tool_input`); `fired` is a payload that was read, whatever tool it
/// names. A new outcome emitted without a vocabulary entry fails here the day it lands, and the
/// partition's sum is checked against the row count.
#[test]
fn the_suggest_vocabulary_is_closed_and_the_census_sums_to_the_fires() {
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");

    // Invalid stdin never reaches the parser: the default outcome, recorded before anything read.
    let invalid = run_hook_suggest_raw(b"not json at all", &cwd, &cache);
    assert_eq!(invalid.code, 0, "{} {}", invalid.stdout, invalid.stderr);
    assert_eq!(
        invalid.stdout.trim(),
        "{}",
        "no injection: the empty payload only"
    );

    // JSON, but the harness has not said what is about to run: still not a fire.
    let no_input = run_hook_suggest_payload(
        serde_json::json!({ "tool_name": "Bash" }),
        &[],
        &cwd,
        &cache,
    );
    assert_eq!(no_input.code, 0, "{} {}", no_input.stdout, no_input.stderr);
    // A null `tool_input` says no more than a missing one.
    let null_input = run_hook_suggest_payload(
        serde_json::json!({ "tool_name": "Bash", "tool_input": null }),
        &[],
        &cwd,
        &cache,
    );
    assert_eq!(
        null_input.code, 0,
        "{} {}",
        null_input.stdout, null_input.stderr
    );

    let fire = |tool: &str, input: Value| {
        run_hook_suggest_payload(
            serde_json::json!({ "tool_name": tool, "tool_input": input }),
            &[],
            &cwd,
            &cache,
        )
    };
    // A shell line the old rule had no suggestion for, and one it did.
    fire(
        "Bash",
        serde_json::json!({ "command": "cargo test --workspace" }),
    );
    fire("Bash", serde_json::json!({ "command": FIRING_SEARCH }));
    // Kimi's structured search surface, and a tool that is not a search at all.
    fire(
        "Grep",
        serde_json::json!({ "pattern": "helper", "path": "src" }),
    );
    fire("Read", serde_json::json!({ "file_path": "src/helper.ts" }));

    let rows = read_hook_rows(&usage_db, "hook-suggest");
    assert_eq!(rows.len(), 7, "one row per fire: {rows:?}");
    let expected: [(&str, Option<&str>); 7] = [
        ("no_payload", None),
        ("no_payload", None),
        ("no_payload", None),
        ("fired", Some("Bash")),
        ("fired", Some("Bash")),
        ("fired", Some("Grep")),
        ("fired", Some("Read")),
    ];
    for (row, (outcome, tool)) in rows.iter().zip(expected) {
        assert_eq!(row["hook"], outcome, "{row}");
        assert_eq!(row["v"], 6, "the thin trigger is v6: {row}");
        match tool {
            Some(tool) => {
                assert_eq!(row["tool"], tool, "{row}");
                assert!(row.get("collect").is_some(), "a fire kicks: {row}");
            }
            None => assert!(
                row.get("collect").is_none(),
                "an unread payload does not kick: {row}"
            ),
        }
    }

    // The partition sums to the fires, and every row landed in one of the two named buckets.
    let census = cort::usage::hook_census_at(&usage_db, "hook-suggest", 0).expect("read usage db");
    let total: i64 = census.values().filter_map(|v| v.as_i64()).sum();
    assert_eq!(total, 7, "the census must close: {census:?}");
    assert_eq!(census.get("no_payload").and_then(Value::as_i64), Some(3));
    assert_eq!(census.get("fired").and_then(Value::as_i64), Some(4));
    assert!(
        census
            .keys()
            .all(|k| cort::hook::SUGGEST_OUTCOMES.contains(&k.as_str())),
        "the vocabulary above must already cover what this binary emits: {census:?}"
    );
}

/// `tool` is an identifier, not content: a name that fits `[A-Za-z0-9_.:-]{1,64}` is recorded
/// verbatim, and everything else collapses to one stable value. The alternatives would be to drop
/// the field (losing "which tool fired" for every MCP-style name) or to record arbitrary payload
/// text into a log that is read by mining.
#[test]
fn an_unrecognisable_tool_name_is_recorded_as_unrecognised() {
    let (_p, cwd, _c, cache) = sandbox();
    let long = "a".repeat(65);
    let cases: [(Option<Value>, &str); 5] = [
        (Some(json!("mcp__x__y")), "mcp__x__y"),
        (Some(json!("has space/and/slash")), "unrecognised"),
        (Some(json!(long)), "unrecognised"),
        (Some(json!(7)), "unrecognised"),
        (None, "unrecognised"),
    ];
    for (tool_name, expected) in cases {
        let mut payload = json!({ "tool_input": { "command": "ls -la" } });
        if let Some(name) = tool_name {
            payload["tool_name"] = name;
        }
        let r = run_hook_suggest_payload(payload, &[], &cwd, &cache);
        assert_eq!(r.code, 0, "{} {}", r.stdout, r.stderr);
        let row = latest_command_row(&cache.join("usage.db"), "hook-suggest");
        assert_eq!(row["tool"], expected, "{row}");
    }
}

/// `help` is a help request only where a command word can be: first, or right after `memory`.
/// Anywhere else it is a value -- `cort memory recall help` searches the ledger for the topic
/// "help", and used to print usage instead of running.
#[test]
fn a_query_word_help_is_a_query_and_not_a_request_for_usage() {
    let (_p, cwd, _c, cache) = sandbox();
    let empty_memory = tempfile::tempdir().unwrap();
    let mem = empty_memory.path().to_str().unwrap();
    let r = run_cort_env(
        &["memory", "recall", "help", "--harness", "claude-code"],
        &cwd,
        &cache,
        &[("CORT_MEMORY_DIR", mem)],
    );
    assert!(
        !r.stdout.contains("\"commands\""),
        "recall of the word help printed usage: {}",
        r.stdout
    );
    // It ran the recall: the sandbox project has no origin remote and the memory dir holds no
    // connection, so the verb answers with a memory error -- and never reaches the network.
    assert_eq!(
        payload(&r)["error"],
        "memory_error",
        "stdout={:?}",
        r.stdout
    );
    assert_ne!(r.code, 0);
}

/// Several queries take `--also`; a second positional word is still clap's error, so an
/// unquoted `recall deploy plan` can never silently become two one-word queries. Since issue
/// #12 that is `invalid_argument` naming the command path, not `unknown_command` with the whole
/// top-level list.
#[test]
fn unquoted_two_word_query_is_refused() {
    let (_p, cwd, _c, cache) = sandbox();
    let empty_memory = tempfile::tempdir().unwrap();
    let mem = empty_memory.path().to_str().unwrap();
    let r = run_cort_env(
        &["memory", "recall", "deploy", "plan"],
        &cwd,
        &cache,
        &[("CORT_MEMORY_DIR", mem)],
    );
    assert_ne!(r.code, 0);
    let p = payload(&r);
    assert_eq!(p["error"], "invalid_argument", "stdout={:?}", r.stdout);
    assert_eq!(
        p["detail"]["command"], "memory recall",
        "stdout={:?}",
        r.stdout
    );
    assert_eq!(p["detail"]["argument"], "plan", "stdout={:?}", r.stdout);
    assert!(
        p["detail"]["message"]
            .as_str()
            .unwrap()
            .contains("unexpected argument"),
        "stdout={:?}",
        r.stdout
    );
    assert!(p["detail"].get("known").is_none(), "stdout={:?}", r.stdout);
}

/// `--also` and `--keys [--lean]` parse and reach the read (here: no connection configured,
/// so a memory error, never the network); both spellings of lean work with and without
/// `--keys`, and giving both at once is refused.
#[test]
fn recall_also_keys_and_lean_parse() {
    let (_p, cwd, _c, cache) = sandbox();
    let empty_memory = tempfile::tempdir().unwrap();
    let mem = empty_memory.path().to_str().unwrap();
    for args in [
        vec!["memory", "recall", "部署", "--also", "deploy"],
        vec![
            "memory", "recall", "部署", "--also", "deploy", "--also", "x",
        ],
        vec!["memory", "recall", "--keys", "deploy"],
        vec!["memory", "recall", "--keys", "deploy", "--lean"],
        vec!["memory", "recall", "deploy", "--lean"],
        vec!["memory", "recall", "deploy", "--format", "json"],
        vec![
            "memory", "recall", "--keys", "deploy", "--also", "部署", "--all",
        ],
    ] {
        let r = run_cort_env(&args, &cwd, &cache, &[("CORT_MEMORY_DIR", mem)]);
        assert_ne!(r.code, 0);
        assert_eq!(
            payload(&r)["error"],
            "memory_error",
            "{args:?} {:?}",
            r.stdout
        );
    }
    // `-f lean` errors are one stderr line, as in every other command group.
    for args in [
        vec!["memory", "recall", "--keys", "deploy", "-f", "lean"],
        vec!["memory", "recall", "deploy", "-f", "lean"],
        vec!["memory", "list", "-f", "lean"],
        vec!["memory", "review", "-f", "lean"],
        vec!["memory", "use", "0123456789", "-f", "lean"],
        vec![
            "memory", "record", "--key", "k", "--claim", "c", "-f", "lean",
        ],
    ] {
        let r = run_cort_env(&args, &cwd, &cache, &[("CORT_MEMORY_DIR", mem)]);
        assert_ne!(r.code, 0);
        assert_eq!(r.stdout, "", "{args:?}");
        assert!(
            r.stderr.starts_with("error: memory_error "),
            "{args:?} {:?}",
            r.stderr
        );
    }
    let r = run_cort_env(
        &["memory", "recall", "deploy", "-f", "json", "--lean"],
        &cwd,
        &cache,
        &[("CORT_MEMORY_DIR", mem)],
    );
    assert_ne!(r.code, 0);
    let p = payload(&r);
    assert_eq!(p["error"], "invalid_argument", "stdout={:?}", r.stdout);
    assert_eq!(
        p["detail"]["command"], "memory recall",
        "stdout={:?}",
        r.stdout
    );
    let message = p["detail"]["message"].as_str().unwrap();
    assert!(message.contains("cannot be used with"), "{message}");
}

/// A reader that is gone (`cort ... | head`) is no failure: no panic, and the usage row is kept.
#[test]
fn a_closed_stdout_is_not_a_crash() {
    let (_p, cwd, _c, cache) = sandbox();
    let mut child = Command::new(cort_bin())
        .args(["usage", "7"])
        .current_dir(&cwd)
        .env("CORT_CACHE_DIR", &cache)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    latest_command_row(&cache.join("usage.db"), "usage");
}

/// An empty or blank `--also` is refused at parse time with a message naming the fix, before
/// any read.
#[test]
fn blank_also_is_refused() {
    let (_p, cwd, _c, cache) = sandbox();
    let empty_memory = tempfile::tempdir().unwrap();
    let mem = empty_memory.path().to_str().unwrap();
    for blank in ["", "   ", "\t"] {
        let r = run_cort_env(
            &["memory", "recall", "deploy", "--also", blank],
            &cwd,
            &cache,
            &[("CORT_MEMORY_DIR", mem)],
        );
        assert_ne!(r.code, 0);
        let p = payload(&r);
        assert_eq!(p["error"], "invalid_argument", "stdout={:?}", r.stdout);
        assert_eq!(p["detail"]["argument"], "--also", "stdout={:?}", r.stdout);
        let message = p["detail"]["message"].as_str().unwrap();
        assert!(message.contains("--also needs a query"), "{message}");
    }
}

/// The usage row names `--also`, `--keys` and `--lean` only when given, so a single-query row
/// is today's row byte for byte.
#[test]
fn recall_usage_row_names_also_keys_and_lean_only_when_given() {
    let (_p, cwd, _c, cache) = sandbox();
    let empty_memory = tempfile::tempdir().unwrap();
    let mem = empty_memory.path().to_str().unwrap();
    let envs = [
        ("CORT_MEMORY_DIR", mem),
        ("CORT_MEMORY_PROJECT", "usage-row-test"),
    ];
    let raw_row = || -> String {
        let conn = rusqlite::Connection::open_with_flags(
            cache.join("usage.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(
            "SELECT args_summary FROM command_log WHERE command = 'memory' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let r = run_cort_env(&["memory", "recall", "deploy"], &cwd, &cache, &envs);
    assert_eq!(payload(&r)["error"], "memory_error", "{:?}", r.stdout);
    assert_eq!(raw_row(), r#"{"harness_declared":"unknown","v":1}"#);
    let r = run_cort_env(
        &[
            "memory", "recall", "--keys", "deploy", "--also", "部署", "--also", "x", "--lean",
        ],
        &cwd,
        &cache,
        &envs,
    );
    assert_eq!(payload(&r)["error"], "memory_error", "{:?}", r.stdout);
    assert_eq!(
        raw_row(),
        r#"{"also":2,"harness_declared":"unknown","keys":true,"lean":true,"v":1}"#
    );
    let r = run_cort_env(
        &["memory", "recall", "deploy", "--also", "部署"],
        &cwd,
        &cache,
        &envs,
    );
    assert_eq!(payload(&r)["error"], "memory_error", "{:?}", r.stdout);
    assert_eq!(
        raw_row(),
        r#"{"also":1,"harness_declared":"unknown","v":1}"#
    );
}

/// The refresh hook names the project of the directory the payload states, before the one its
/// process merely inherited, and records `no_payload` when stdin was not JSON.
#[test]
fn a_refresh_row_names_the_payload_directory_and_the_vocabulary_is_closed() {
    use std::io::Write;
    use std::process::Stdio;
    let (_p, cwd, _c, cache) = sandbox();
    let usage_db = cache.join("usage.db");
    let elsewhere = tempfile::tempdir().unwrap();
    let mut payload = edit_payload(None);
    payload["cwd"] = json!(cwd.to_str().unwrap());
    let r = run_hook_refresh_with(&[], payload, elsewhere.path(), &cache);
    assert_eq!((r.code, r.stdout.as_str()), (0, "{}\n"), "{}", r.stderr);

    let mut child = Command::new(cort_bin())
        .arg("hook-refresh")
        .current_dir(elsewhere.path())
        .env("CORT_CACHE_DIR", &cache)
        .env("CORT_MEMORY_DIR", cache.join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"not json").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        (out.status.code(), out.stdout.as_slice()),
        (Some(0), &b"{}\n"[..])
    );

    let conn = rusqlite::Connection::open(&usage_db).unwrap();
    let project: String = conn
        .query_row(
            "SELECT project_id FROM command_log WHERE command = 'hook-refresh' ORDER BY id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(project, project_id_for(cwd.to_str().unwrap()));
    // A row an index-repairing version left behind is still named, not `unknown/`.
    conn.execute(
        "UPDATE command_log SET args_summary = '{\"hook\":\"already_current\",\"v\":6}' WHERE id = 1",
        [],
    )
    .unwrap();
    let census = cort::usage::hook_census_at(&usage_db, "hook-refresh", 0).unwrap();
    assert_eq!(
        json!(census),
        json!({"already_current": 1, "no_payload": 1}),
        "the census must cover what this binary emits and what old ones did"
    );
    let r = run_hook_refresh_with(&[], edit_payload(None), &cwd, &cache);
    assert_eq!(r.code, 0);
    assert_eq!(
        latest_command_row(&usage_db, "hook-refresh")["hook"],
        "fired"
    );
}
