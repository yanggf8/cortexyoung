//! `cort remind` at the command line, with no network: the memory database is never
//! configured, so every verb that gets past its own argument checks stops at the config --
//! and the checks that need no network (a malformed `--on`, the `--of` rule) refuse before
//! the config is read at all.

use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    memory: PathBuf,
    cache: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("demo");
        let memory = root.join("memory-data");
        let cache = root.join("cache");
        let home = root.join("home");
        for path in [&repo, &home] {
            fs::create_dir_all(path).unwrap();
        }
        assert!(Command::new("git")
            .arg("init")
            .arg(&repo)
            .output()
            .unwrap()
            .status
            .success());
        assert!(Command::new("git")
            .current_dir(&repo)
            .args(["remote", "add", "origin", "https://example.com/demo.git"])
            .output()
            .unwrap()
            .status
            .success());
        Self {
            _temp: temp,
            repo,
            memory,
            cache,
            home,
        }
    }

    fn run(&self, args: &[&str]) -> (Output, Value) {
        let output = self.run_raw(args);
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "stdout: {} stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, value)
    }

    /// The same invocation without the JSON-on-stdout assumption: a lean error puts one line
    /// on stderr and nothing on stdout, which is exactly what this asserts around.
    fn run_raw(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cort"))
            .current_dir(&self.repo)
            .env("CORT_MEMORY_DIR", &self.memory)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("HOME", &self.home)
            .env_remove("CORT_MEMORY_PROJECT")
            .env_remove("CLAUDECAT_MEMORY_PROJECT")
            .args(args)
            .output()
            .unwrap()
    }

    /// Since issue #12 a lean-requested failure is one `error:` line on stderr with stdout
    /// empty; anything else keeps the pretty JSON envelope on stdout.
    fn assert_unconfigured(&self, args: &[&str]) {
        let output = self.run_raw(args);
        assert!(!output.status.success(), "{args:?}");
        let lean = args
            .windows(2)
            .any(|w| w == ["-f", "lean"] || w == ["--format", "lean"])
            || args
                .iter()
                .any(|a| *a == "-f=lean" || *a == "--format=lean");
        if lean {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{args:?}");
            assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
            assert!(
                stderr.starts_with("error: memory_error ") && stderr.contains("not configured"),
                "{args:?}: {stderr}"
            );
            return;
        }
        let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "{args:?} stdout: {} stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert_eq!(value["error"], "memory_error", "{args:?}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("not configured"), "{args:?}: {message}");
    }
}

#[test]
fn remind_help_lists_every_verb() {
    let f = Fixture::new();
    for args in [
        vec!["remind", "--help"],
        vec!["remind", "-h"],
        vec!["remind", "help"],
    ] {
        let (output, value) = f.run(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(value["usage"], "cort remind <command> [options]");
        let mut verbs: Vec<&str> = value["commands"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        verbs.sort();
        assert_eq!(
            verbs,
            ["add", "close", "defer", "edit", "list", "note", "note rm", "show", "wake"],
            "{args:?}"
        );
        let add = value["commands"]["add"].as_str().unwrap();
        for flag in [
            "--text",
            "--on",
            "--lead",
            "--blocks",
            "--force",
            "--supersedes",
            "--wake",
            "--dry-run",
            "--harness",
            "--root",
            "--format",
        ] {
            assert!(add.contains(flag), "{add} lacks {flag}");
        }
        // Issue #14 (item 4): the help states the length limits, in characters.
        let note = value["note"].as_str().unwrap();
        for limit in ["600 characters", "64 characters", "300 characters"] {
            assert!(note.contains(limit), "{note} lacks {limit}");
        }
        assert!(note.contains("counted in characters"), "{note}");
        let edit = value["commands"]["edit"].as_str().unwrap();
        for flag in ["--text", "--note", "--dry-run"] {
            assert!(edit.contains(flag), "{edit} lacks {flag}");
        }
        let note_rm = value["commands"]["note rm"].as_str().unwrap();
        assert!(note_rm.contains("<N>"), "{note_rm}");
        assert!(note_rm.contains("--dry-run"), "{note_rm}");
        let show = value["commands"]["show"].as_str().unwrap();
        assert!(show.contains("cort remind show"), "{show}");
        let defer = value["commands"]["defer"].as_str().unwrap();
        for flag in ["--on", "--note"] {
            assert!(defer.contains(flag), "{defer} lacks {flag}");
        }
        let close = value["commands"]["close"].as_str().unwrap();
        assert!(close.contains("done|moot|duplicate"), "{close}");
        assert!(close.contains("--of"), "{close}");
        let list = value["commands"]["list"].as_str().unwrap();
        for flag in ["--open", "--closed", "--all", "--match"] {
            assert!(list.contains(flag), "{list} lacks {flag}");
        }
    }
    let (_, value) = f.run(&["remind", "defer", "--help"]);
    let keys: Vec<&String> = value["commands"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["defer"]);
    assert!(!f.cache.exists(), "--help must not touch the cache");
}

#[test]
fn top_level_usage_lists_remind() {
    let f = Fixture::new();
    let (output, value) = f.run(&["--help"]);
    assert!(output.status.success());
    let line = value["commands"]["remind"].as_str().unwrap();
    for verb in ["add", "list", "show", "defer", "close", "edit", "note"] {
        assert!(line.contains(verb), "{line}");
    }
    assert!(line.contains("cort remind --help"), "{line}");
    let (_, value) = f.run(&["nonsense"]);
    assert!(value["detail"]["known"]
        .as_array()
        .unwrap()
        .contains(&json!("remind")));
}

#[test]
fn malformed_on_refused_before_network() {
    let f = Fixture::new();
    for bad in [
        "2026-13-01",
        "2026-02-30",
        "21/11/2026",
        "2026-11-21+8",
        "2026-11-21+15:00",
    ] {
        for args in [
            vec!["remind", "add", "--on", bad, "--text", "task"],
            vec!["remind", "defer", "0011223344556677", "--on", bad],
        ] {
            let (output, value) = f.run(&args);
            assert!(!output.status.success(), "{bad}: {args:?}");
            assert_eq!(value["error"], "memory_error", "{bad}: {args:?}: {value}");
            let message = value["detail"]["message"].as_str().unwrap();
            assert!(message.starts_with("remind_date_invalid"), "{bad}: {value}");
        }
    }
    // The refusal fires before the ledger is opened: with a date that parses, the same
    // command gets as far as the (missing) config.
    let (_, value) = f.run(&["remind", "add", "--on", "2026-12-01", "--text", "task"]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.contains("not configured"), "{value}");
}

#[test]
fn unconfigured_add_reports_memory_config_error() {
    let f = Fixture::new();
    f.assert_unconfigured(&[
        "remind",
        "add",
        "--on",
        "2026-12-01",
        "--text",
        "NUC boot auto-recovery",
        "--lead",
        "2",
        "--blocks",
        "nuc-boot",
        "--harness",
        "codex",
    ]);
    f.assert_unconfigured(&[
        "remind",
        "add",
        "--on",
        "2026-12-01+08:00",
        "--text",
        "task",
    ]);
    f.assert_unconfigured(&["remind", "list"]);
    f.assert_unconfigured(&["remind", "list", "--all", "-f", "lean"]);
    f.assert_unconfigured(&["remind", "list", "--closed"]);
    f.assert_unconfigured(&["remind", "list", "--match", "nuc", "boot"]);
    f.assert_unconfigured(&["remind", "list", "0011223344556677"]);
    f.assert_unconfigured(&[
        "remind",
        "defer",
        "0011223344556677",
        "--on",
        "2026-12-08",
        "--note",
        "next one",
    ]);
    // #29 flipped: a done close without --note is refused from the arguments alone,
    // before the config is even consulted.
    let (_, value) = f.run(&["remind", "close", "0011223344556677", "--reason", "done"]);
    assert_eq!(value["error"], "remind_note_required", "{value}");
    assert!(
        value["detail"]["message"]
            .as_str()
            .unwrap()
            .starts_with("remind_note_required"),
        "{value}"
    );
    f.assert_unconfigured(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "done",
        "--note",
        "result",
    ]);
    f.assert_unconfigured(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "duplicate",
        "--of",
        "9988776655443322",
    ]);
    // An unknown harness or close reason is an argument error (issue #12), and a bad lead a
    // bounds refusal; neither is a config error.
    let (_, value) = f.run(&[
        "remind",
        "add",
        "--on",
        "2026-12-01",
        "--text",
        "t",
        "--harness",
        "vim",
    ]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["command"], "remind add", "{value}");
    let (_, value) = f.run(&["remind", "close", "0011223344556677", "--reason", "bored"]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["command"], "remind close", "{value}");
    assert_eq!(value["detail"]["argument"], "--reason", "{value}");
    let (_, value) = f.run(&["remind", "list", "--open", "--closed"]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["command"], "remind list", "{value}");
    let (_, value) = f.run(&[
        "remind",
        "add",
        "--on",
        "2026-12-01",
        "--text",
        "t",
        "--lead",
        "31",
    ]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("remind_lead_invalid"), "{value}");
}

#[test]
fn usage_row_omits_reminder_text() {
    let f = Fixture::new();
    let secret = "zebra-quokka private words";
    for args in [
        vec![
            "remind",
            "add",
            "--on",
            "2026-12-01",
            "--text",
            secret,
            "--blocks",
            "zebra-blocks",
        ],
        vec![
            "remind",
            "defer",
            "0011223344556677",
            "--on",
            "2026-12-08",
            "--note",
            "zebra-note",
        ],
        vec![
            "remind",
            "close",
            "0011223344556677",
            "--reason",
            "moot",
            "--note",
            "zebra-note",
        ],
        vec!["remind", "list", "--match", "zebra-match"],
    ] {
        let (output, _) = f.run(&args);
        assert!(!output.status.success());
    }
    let db = fs::read(f.cache.join("usage.db")).unwrap();
    let bytes = String::from_utf8_lossy(&db);
    assert!(bytes.contains("remind"));
    for verb in ["add", "defer", "close", "list"] {
        assert!(
            bytes.contains(&format!("\"verb\":\"{verb}\"")),
            "{verb} not recorded"
        );
    }
    for word in ["zebra", "quokka"] {
        assert!(!bytes.contains(word), "{word} leaked into usage.db");
    }
}

/// Round 2 of issue #12: the `--of`/`--by` pairing rules live in clap now. A missing partner
/// (`--reason duplicate` without `--of`) is clap's own required-argument refusal, and a flag
/// beside a reason it does not belong to is refused in the same `invalid_argument` shape
/// naming the flag; every one fires before the config is read. The store keeps its own refusal
/// for library callers, and a well-formed shape still gets as far as the config.
#[test]
fn close_pairing_rules_are_argument_errors_before_network() {
    let f = Fixture::new();
    let cases: [(Vec<&str>, &str); 7] = [
        (
            vec!["close", "0011223344556677", "--reason", "duplicate"],
            "--of",
        ),
        (
            vec!["close", "0011223344556677", "--reason", "superseded"],
            "--by",
        ),
        (
            vec![
                "close",
                "0011223344556677",
                "--reason",
                "done",
                "--of",
                "9988776655443322",
            ],
            "--of",
        ),
        (
            vec![
                "close",
                "0011223344556677",
                "--reason",
                "moot",
                "--by",
                "9988776655443322",
            ],
            "--by",
        ),
        // Both directions wrong at once: clap's missing-partner refusal (`--by`) fires during
        // parsing, before the extra `--of` can be refused.
        (
            vec![
                "close",
                "0011223344556677",
                "--reason",
                "superseded",
                "--of",
                "9988776655443322",
            ],
            "--by",
        ),
        (
            vec![
                "close",
                "0011223344556677",
                "--reason",
                "superseded",
                "--by",
                "9988776655443322",
                "--of",
                "9988776655443322",
            ],
            "--of",
        ),
        (
            vec![
                "close",
                "0011223344556677",
                "--reason",
                "duplicate",
                "--of",
                "9988776655443322",
                "--by",
                "9988776655443322",
            ],
            "--by",
        ),
    ];
    for (args, flag) in cases {
        let mut full = vec!["remind"];
        full.extend_from_slice(&args);
        let (_, value) = f.run(&full);
        assert_eq!(value["error"], "invalid_argument", "{args:?}: {value}");
        assert_eq!(
            value["detail"]["command"], "remind close",
            "{args:?}: {value}"
        );
        assert_eq!(value["detail"]["argument"], flag, "{args:?}: {value}");
        assert!(value["detail"].get("known").is_none(), "{args:?}: {value}");
    }
    // The same refusal under lean is the one stderr line naming the flag.
    let out = f.run_raw(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "superseded",
        "-flean",
    ]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
    assert!(
        stderr.starts_with("error: invalid_argument --by:"),
        "stderr={stderr}"
    );
    // A well-formed pairing gets past the rules and reaches the config check.
    for good in [
        vec![
            "close",
            "0011223344556677",
            "--reason",
            "duplicate",
            "--of",
            "9988776655443322",
        ],
        vec![
            "close",
            "0011223344556677",
            "--reason",
            "superseded",
            "--by",
            "9988776655443322",
        ],
    ] {
        let mut full = vec!["remind"];
        full.extend_from_slice(&good);
        let (_, value) = f.run(&full);
        assert_eq!(value["error"], "memory_error", "{good:?}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("not configured"), "{good:?}: {value}");
    }
}

/// Issue #12's own command: a bad `--reason` under `--format lean` is exactly one line on
/// stderr, stdout empty, exit 1. The JSON contract it replaces printed pretty JSON to stdout,
/// so `| tail -1` showed only `}` and every failure looked like success.
#[test]
fn a_bad_reason_under_lean_is_one_stderr_line() {
    let f = Fixture::new();
    let out = f.run_raw(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "done: verified everything",
        "--format",
        "lean",
    ]);
    assert_eq!(out.status.code(), Some(1), "stderr={:?}", out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
    assert!(
        stderr.starts_with("error: invalid_argument --reason:"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("expected done|moot|duplicate|superseded"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("(got 'done: verified everything')"),
        "stderr={stderr}"
    );
    // The same refusal in json keeps the pretty envelope on stdout with the structured
    // detail: the command path, the argument, the expected values, and no command list.
    let (_, value) = f.run(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "bogus",
        "--format",
        "json",
    ]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["command"], "remind close", "{value}");
    assert_eq!(value["detail"]["argument"], "--reason", "{value}");
    let expected = value["detail"]["expected"].as_array().unwrap();
    assert!(expected.contains(&json!("superseded")), "{value}");
    assert!(value["detail"].get("known").is_none(), "{value}");
}

/// Round 2: clap's did-you-mean survives the mapping. A mistyped flag names the suggestion in
/// `detail.suggest`, the message keeps clap's `tip:` line while still dropping the Usage dump,
/// and the lean line ends with `(did you mean '--reason'?)`.
#[test]
fn a_mistyped_flag_keeps_claps_did_you_mean() {
    let f = Fixture::new();
    let (_, value) = f.run(&["remind", "close", "0011223344556677", "--reson", "done"]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["suggest"], "--reason", "{value}");
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(
        message.contains("a similar argument exists: '--reason'"),
        "{value}"
    );
    assert!(!message.contains("Usage:"), "{value}");
    assert!(!message.contains("For more information"), "{value}");
    let out = f.run_raw(&[
        "remind",
        "close",
        "0011223344556677",
        "--reson",
        "done",
        "-f",
        "lean",
    ]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
    assert!(
        stderr.contains("(did you mean '--reason'?)"),
        "stderr={stderr}"
    );
}

/// The error format is peeked the way clap reads `--format` (round 2): attached spellings
/// count, and a `--` ends the reading -- after it the words are a value, not cort's, so the
/// same refusal stays json-on-stdout.
#[test]
fn error_format_peek_matches_clap_reading() {
    let f = Fixture::new();
    let spellings: [&[&str]; 5] = [
        &["-f", "lean"],
        &["--format", "lean"],
        &["-f=lean"],
        &["-flean"],
        &["--format=lean"],
    ];
    for spelling in spellings {
        let mut args = vec!["remind", "close", "0011223344556677", "--reason", "bogus"];
        args.extend_from_slice(spelling);
        let out = f.run_raw(&args);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "",
            "{spelling:?}: stdout must stay empty"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.lines().count(), 1, "{spelling:?}: {stderr}");
        assert!(
            stderr.starts_with("error: invalid_argument --reason:"),
            "{spelling:?}: {stderr}"
        );
    }
    // The same words after `--` are a value: the error renders json, on stdout.
    let (_, value) = f.run(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "bogus",
        "--",
        "-f",
        "lean",
    ]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["command"], "remind close", "{value}");
}

/// The help names the new reason, both id flags (both ids, like the positional), and the
/// pairing rule in the note.
#[test]
fn help_lists_superseded_by_and_the_pairing_note() {
    let f = Fixture::new();
    let (_, value) = f.run(&["remind", "--help"]);
    let close = value["commands"]["close"].as_str().unwrap();
    assert!(close.contains("done|moot|duplicate|superseded"), "{close}");
    assert!(close.contains("--of <ID>"), "{close}");
    assert!(close.contains("--by <ID>"), "{close}");
    let note = value["note"].as_str().unwrap();
    assert!(
        note.contains("duplicate needs --of <id>; superseded needs --by <newer id>"),
        "{note}"
    );
}

#[test]
fn timed_on_and_optional_lead_at_the_command_line() {
    let f = Fixture::new();
    for on in ["2099-12-01T21:30", "2099-12-01T21:30+08:00"] {
        f.assert_unconfigured(&["remind", "add", "--on", on, "--text", "task"]);
        f.assert_unconfigured(&["remind", "add", "--on", on, "--text", "task", "--lead", "2"]);
        f.assert_unconfigured(&["remind", "defer", "0011223344556677", "--on", on]);
    }
    for bad in ["2099-12-01T24:00", "2099-12-01T21:30Z"] {
        let (_, value) = f.run(&["remind", "add", "--on", bad, "--text", "task"]);
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("remind_date_invalid: {bad}")),
            "{value}"
        );
        assert!(message.contains("YYYY-MM-DDTHH:MM"), "{value}");
    }
    let (_, value) = f.run(&["remind", "--help"]);
    let add = value["commands"]["add"].as_str().unwrap();
    assert!(add.contains("[--lead <LEAD>]"), "{add}");
    let note = value["note"].as_str().unwrap();
    assert!(note.contains("YYYY-MM-DDTHH:MM"), "{note}");
}

/// Issue #14 (item 2): the bad `--reason` refusal carries the hint that free text
/// goes in `--note`, in JSON detail and on the lean line; other commands' `--reason`
/// refusals do not gain it.
#[test]
fn a_bad_close_reason_carries_the_note_hint() {
    let f = Fixture::new();
    let (_, value) = f.run(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "done: verified everything",
    ]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["argument"], "--reason", "{value}");
    assert_eq!(
        value["detail"]["hint"], "free text goes in --note",
        "{value}"
    );
    let out = f.run_raw(&[
        "remind",
        "close",
        "0011223344556677",
        "--reason",
        "done: verified everything",
        "-f",
        "lean",
    ]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
    assert!(
        stderr.contains("hint='free text goes in --note'"),
        "{stderr}"
    );
    // The hint is specific to `remind close --reason`, not every --reason.
    let (_, value) = f.run(&["question", "close", "0011223344556677", "--reason", "bogus"]);
    assert!(value["detail"].get("hint").is_none(), "{value}");
    // A missing --reason is not a bad value: no hint rides on that refusal.
    let (_, value) = f.run(&["remind", "close", "0011223344556677"]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    assert_eq!(value["detail"]["argument"], "--reason", "{value}");
    assert!(value["detail"].get("hint").is_none(), "{value}");
}

/// Issue #14 (item 4): a too-long argument is the structured `remind_too_long`
/// error -- argument, length in characters, limit, unit -- never `memory_error`,
/// in JSON and as one lean line. ~700 CJK characters are 700, not 2,100 bytes.
#[test]
fn too_long_arguments_are_structured_remind_too_long() {
    let f = Fixture::new();
    let text = "重".repeat(700);
    let (_, value) = f.run(&["remind", "add", "--on", "2099-12-01", "--text", &text]);
    assert_eq!(value["error"], "remind_too_long", "{value}");
    let detail = &value["detail"];
    assert_eq!(detail["argument"], "--text", "{value}");
    assert_eq!(detail["length"], 700, "{value}");
    assert_eq!(detail["limit"], 600, "{value}");
    assert_eq!(detail["unit"], "characters", "{value}");
    assert_eq!(
        detail["message"], "--text is 700 characters; the limit is 600 characters",
        "{value}"
    );
    // The same bound on the other arguments, each refused before any network read.
    let (_, value) = f.run(&[
        "remind",
        "add",
        "--on",
        "2099-12-01",
        "--text",
        "t",
        "--blocks",
        &"b".repeat(65),
    ]);
    assert_eq!(value["error"], "remind_too_long", "{value}");
    assert_eq!(value["detail"]["argument"], "--blocks", "{value}");
    assert_eq!(value["detail"]["length"], 65, "{value}");
    assert_eq!(value["detail"]["limit"], 64, "{value}");
    let note = "註".repeat(301);
    for args in [
        vec![
            "remind",
            "defer",
            "0011223344556677",
            "--on",
            "2099-12-01",
            "--note",
            &note,
        ],
        vec![
            "remind",
            "close",
            "0011223344556677",
            "--reason",
            "done",
            "--note",
            &note,
        ],
        vec![
            "remind",
            "edit",
            "0011223344556677",
            "--text",
            "t",
            "--note",
            &note,
        ],
    ] {
        let (_, value) = f.run(&args);
        assert_eq!(value["error"], "remind_too_long", "{args:?}: {value}");
        assert_eq!(value["detail"]["argument"], "--note", "{args:?}: {value}");
        assert_eq!(value["detail"]["length"], 301, "{args:?}: {value}");
        assert_eq!(value["detail"]["limit"], 300, "{args:?}: {value}");
    }
    let (_, value) = f.run(&["remind", "edit", "0011223344556677", "--text", &text]);
    assert_eq!(value["error"], "remind_too_long", "{value}");
    assert_eq!(value["detail"]["argument"], "--text", "{value}");
    // Lean: exactly one stderr line naming the count and the limit.
    let out = f.run_raw(&[
        "remind",
        "add",
        "--on",
        "2099-12-01",
        "--text",
        &text,
        "-f",
        "lean",
    ]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
    assert!(
        stderr.starts_with(
            "error: remind_too_long --text is 700 characters; the limit is 600 characters"
        ),
        "stderr={stderr}"
    );
}

/// Issue #14 (items 5+6): every remind subcommand honours `--format lean` for its
/// errors too (one stderr line, empty stdout), `show` answers exactly like
/// `list <id>`, and the new verbs reach the same unconfigured stop as the old ones.
#[test]
fn lean_errors_cover_every_remind_subcommand() {
    let f = Fixture::new();
    for args in [
        vec![
            "remind",
            "add",
            "--on",
            "2099-12-01",
            "--text",
            "t",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "add",
            "--on",
            "2099-12-01",
            "--text",
            "t",
            "--dry-run",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "add",
            "--on",
            "2099-12-01",
            "--text",
            "t",
            "--supersedes",
            "0011223344556677",
            "-f",
            "lean",
        ],
        vec!["remind", "list", "-f", "lean"],
        vec!["remind", "list", "0011223344556677", "-f", "lean"],
        vec!["remind", "show", "0011223344556677", "-f", "lean"],
        vec![
            "remind",
            "defer",
            "0011223344556677",
            "--on",
            "2099-12-01",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "defer",
            "0011223344556677",
            "--on",
            "2099-12-01",
            "--dry-run",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "close",
            "0011223344556677",
            "--reason",
            "done",
            "--note",
            "result",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "close",
            "0011223344556677",
            "--reason",
            "done",
            "--note",
            "result",
            "--dry-run",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "edit",
            "0011223344556677",
            "--text",
            "new",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "edit",
            "0011223344556677",
            "--text",
            "new",
            "--dry-run",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "note",
            "rm",
            "0011223344556677",
            "1",
            "-f",
            "lean",
        ],
        vec![
            "remind",
            "note",
            "rm",
            "0011223344556677",
            "1",
            "--dry-run",
            "-f",
            "lean",
        ],
    ] {
        f.assert_unconfigured(&args);
    }
    // JSON show is the same stop as list <id>.
    for args in [
        vec!["remind", "show", "0011223344556677"],
        vec!["remind", "edit", "0011223344556677", "--text", "new"],
        vec!["remind", "wake", "0011223344556677", "--to", "h/zebra"],
        vec!["remind", "note", "rm", "0011223344556677", "1"],
    ] {
        f.assert_unconfigured(&args);
    }
}

/// Issue #14 (items 1+6): the usage row names `show` (not `list`) for the alias,
/// `edit` and `note-rm` for the new verbs, and tags a dry run with `dry_run: true`
/// -- and, as before, no reminder word ever enters the row.
#[test]
fn usage_row_names_show_edit_note_rm_and_dry_run() {
    let f = Fixture::new();
    for args in [
        vec!["remind", "show", "0011223344556677"],
        vec!["remind", "edit", "0011223344556677", "--text", "zebra-new"],
        vec!["remind", "wake", "0011223344556677", "--to", "h/zebra"],
        vec!["remind", "note", "rm", "0011223344556677", "1"],
        vec![
            "remind",
            "add",
            "--on",
            "2099-12-01",
            "--text",
            "zebra-probe",
            "--dry-run",
        ],
        vec![
            "remind",
            "close",
            "0011223344556677",
            "--reason",
            "done",
            "--note",
            "result",
            "--dry-run",
        ],
    ] {
        let (output, _) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
    }
    let db = fs::read(f.cache.join("usage.db")).unwrap();
    let bytes = String::from_utf8_lossy(&db);
    for verb in ["show", "edit", "wake", "note-rm"] {
        assert!(
            bytes.contains(&format!("\"verb\":\"{verb}\"")),
            "{verb} not recorded: {bytes}"
        );
    }
    assert!(
        bytes.contains("\"dry_run\":true"),
        "dry_run not tagged: {bytes}"
    );
    assert!(!bytes.contains("zebra"), "zebra leaked into usage.db");
}

/// `wake` needs exactly one of `--to` and `--none`, and a malformed window is refused before the
/// memory config is read, on `wake` and on `add` alike.
#[test]
fn wake_arguments_are_checked_before_the_network() {
    let f = Fixture::new();
    let id = "0011223344556677";
    for args in [
        vec!["remind", "wake", id],
        vec!["remind", "wake", id, "--to", "h/w", "--none"],
        vec!["remind", "wake", id, "--to", "no-slash"],
        vec![
            "remind",
            "add",
            "--on",
            "2099-12-01",
            "--text",
            "t",
            "--wake",
            "a/b/c",
        ],
    ] {
        let (output, value) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
        let said = value.to_string();
        assert!(!said.contains("not configured"), "{args:?}: {said}");
        if args.len() > 4 && !args.contains(&"--none") {
            assert!(said.contains("remind_wake_invalid"), "{args:?}: {said}");
        }
    }
}
