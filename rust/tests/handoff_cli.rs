//! `cort snap`, `cort sleep` and `cort handoff` at the command line, with no network: the
//! memory database is never configured, so every verb that gets past its own argument checks
//! stops at the config -- and the checks that need no network (the item bounds, the parallel
//! list shapes, the missing flags) refuse before the config is read at all.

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
        let output = Command::new(env!("CARGO_BIN_EXE_cort"))
            .current_dir(&self.repo)
            .env("CORT_MEMORY_DIR", &self.memory)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("HOME", &self.home)
            .env_remove("CORT_MEMORY_PROJECT")
            .env_remove("CLAUDECAT_MEMORY_PROJECT")
            .args(args)
            .output()
            .unwrap();
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            if output.stdout.is_empty() {
                return Value::Null;
            }
            panic!(
                "stdout: {} stderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, value)
    }

    /// The refusal of a check that needs no network: it answers before the config is read.
    fn assert_refused(&self, args: &[&str], prefix: &str) {
        let (output, value) = self.run(args);
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(value["error"], "memory_error", "{args:?}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.starts_with(prefix), "{args:?}: {message}");
    }

    fn assert_unconfigured(&self, args: &[&str]) {
        let (output, value) = self.run(args);
        assert!(!output.status.success(), "{args:?}");
        if value.is_null() {
            // A `--format lean` error is one stderr line and nothing on stdout (issue #12).
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
            assert!(
                stderr.starts_with("error: memory_error ") && stderr.contains("not configured"),
                "{args:?}: {stderr}"
            );
            return;
        }
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("not configured"), "{args:?}: {message}");
    }
}

#[test]
fn handoff_help_lists_its_verbs() {
    let f = Fixture::new();
    for args in [
        vec!["handoff", "--help"],
        vec!["handoff", "-h"],
        vec!["handoff", "help"],
    ] {
        let (output, value) = f.run(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(value["usage"], "cort handoff <command> [options]");
        let mut verbs: Vec<&str> = value["commands"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        verbs.sort();
        assert_eq!(verbs, ["adopt", "drop", "list", "note"], "{args:?}");
        let adopt = value["commands"]["adopt"].as_str().unwrap();
        assert!(adopt.contains("--session"), "{adopt}");
        let drop = value["commands"]["drop"].as_str().unwrap();
        assert!(drop.contains("--why"), "{drop}");
    }
    // A verb's own help narrows to that verb.
    let (_, value) = f.run(&["handoff", "adopt", "--help"]);
    let keys: Vec<&String> = value["commands"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["adopt"]);
    // snap answers from the top-level usage, narrowed to its line.
    let (_, value) = f.run(&["snap", "--help"]);
    let keys: Vec<&String> = value["commands"].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["snap"]);
    assert!(!f.cache.exists(), "--help must not touch the cache");
}

#[test]
fn top_level_usage_lists_the_handoff_commands() {
    let f = Fixture::new();
    let (output, value) = f.run(&["--help"]);
    assert!(output.status.success());
    assert!(value["commands"]["handoff"]
        .as_str()
        .unwrap()
        .contains("cort handoff --help"));
    // The document shape of the parallel lists is in each line.
    assert!(value["commands"]["snap"]
        .as_str()
        .unwrap()
        .contains("by index"));
    assert!(value["commands"]["sleep"]
        .as_str()
        .unwrap()
        .contains("one entry per --item"));
    let (_, value) = f.run(&["nonsense"]);
    for name in ["snap", "sleep", "handoff"] {
        assert!(
            value["detail"]["known"]
                .as_array()
                .unwrap()
                .contains(&json!(name)),
            "{name} missing from the known list"
        );
    }
}

#[test]
fn snap_argument_shapes_are_refused_before_the_network() {
    let f = Fixture::new();
    // Without --session (and without CORT_SESSION), snap/sleep refuse before config; with
    // either they reach config.
    for args in [
        vec!["snap"],
        vec!["snap", "--role", "integrator"],
        vec!["sleep"],
        vec!["sleep", "--role", "integrator"],
    ] {
        f.assert_refused(&args, "handoff_session_empty");
    }
    f.assert_unconfigured(&["snap", "--session", "s1"]);
    f.assert_unconfigured(&["sleep", "--session", "s1"]);
    // CORT_SESSION supplies --session when omitted.
    let output = Command::new(env!("CARGO_BIN_EXE_cort"))
        .current_dir(&f.repo)
        .env("CORT_MEMORY_DIR", &f.memory)
        .env("CORT_CACHE_DIR", &f.cache)
        .env("HOME", &f.home)
        .env("CORT_SESSION", "env-session-1")
        .env_remove("CORT_MEMORY_PROJECT")
        .env_remove("CLAUDECAT_MEMORY_PROJECT")
        .args(["snap", "--role", "integrator"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!output.status.success());
    assert!(
        value["detail"]["message"]
            .as_str()
            .unwrap()
            .contains("not configured"),
        "{value}"
    );
    // A blank session is a bounds refusal, not a clap one.
    f.assert_refused(
        &["sleep", "--role", "r", "--session", ""],
        "handoff_session_empty",
    );
    // Item text is bounded at 300 bytes.
    let long = "x".repeat(301);
    f.assert_refused(
        &["snap", "--role", "r", "--session", "s1", "--item", &long],
        "handoff_item_too_long",
    );
    f.assert_refused(
        &[
            "sleep",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            &long,
            "--status",
            "done",
        ],
        "handoff_item_too_long",
    );
    // At most 20 items.
    let mut many = vec![
        "snap".to_string(),
        "--role".into(),
        "r".into(),
        "--session".into(),
        "s1".into(),
    ];
    for i in 0..21 {
        many.push("--item".into());
        many.push(format!("item {i}"));
    }
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    f.assert_refused(&many, "handoff_too_many_items");
    // A parallel list that is given needs exactly one entry per item: longer refuses...
    f.assert_refused(
        &[
            "snap",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "one",
            "--probe",
            "a",
            "--probe",
            "b",
        ],
        "handoff_list_length: --probe has 2 entries for 1 --item values",
    );
    // ...and so does shorter (it used to pad silently, so an entry could land on the wrong item).
    f.assert_refused(
        &[
            "snap",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "one",
            "--item",
            "two",
            "--until",
            "2099-12-20",
        ],
        "handoff_list_length: --until has 1 entries for 2 --item values",
    );
    // Equal length, with an empty entry to skip an item, gets as far as the config.
    f.assert_unconfigured(&[
        "snap",
        "--role",
        "r",
        "--session",
        "s1",
        "--item",
        "one",
        "--item",
        "two",
        "--probe",
        "cort status",
        "--probe",
        "",
        "--until",
        "",
        "--until",
        "2099-12-20",
    ]);
}

/// The binding of each parallel list to its items, observed with no network through the length
/// limits: the over-long entry sits at index 1 and the refusal must name item 1, so an entry
/// that landed on item 0 (or was dropped) would name the wrong item or none.
#[test]
fn parallel_entries_bind_to_their_item_index() {
    let f = Fixture::new();
    let probe = "p".repeat(301);
    f.assert_refused(
        &[
            "snap",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "a",
            "--item",
            "b",
            "--probe",
            "",
            "--probe",
            &probe,
        ],
        "handoff_probe_too_long: item 1 probe",
    );
    let until = "u".repeat(101);
    f.assert_refused(
        &[
            "snap",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "a",
            "--item",
            "b",
            "--until",
            "",
            "--until",
            &until,
        ],
        "handoff_until_too_long: item 1 until",
    );
    let why = "w".repeat(201);
    for (flag, long, code) in [
        ("--probe", &probe, "handoff_probe_too_long: item 1 probe"),
        ("--until", &until, "handoff_until_too_long: item 1 until"),
        ("--why", &why, "handoff_why_too_long: item 1 why"),
    ] {
        f.assert_refused(
            &[
                "sleep",
                "--role",
                "r",
                "--session",
                "s1",
                "--item",
                "a",
                "--status",
                "done",
                "--item",
                "b",
                "--status",
                "done",
                flag,
                "",
                flag,
                long,
            ],
            code,
        );
    }
    // Sleep's lists are length-checked like snap's.
    f.assert_refused(
        &[
            "sleep",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "a",
            "--status",
            "done",
            "--item",
            "b",
            "--status",
            "done",
            "--probe",
            "x",
        ],
        "handoff_list_length: --probe has 1 entries for 2 --item values",
    );
}

#[test]
fn until_must_be_a_real_future_date_or_free_text() {
    let f = Fixture::new();
    let snap = |until: &str| {
        f.run(&[
            "snap",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "a",
            "--until",
            until,
        ])
    };
    for bad in [
        "2026/12/20",
        "2099-12-20 ",
        "2099-02-30",
        "2099-12-20T09:00",
    ] {
        let (_, value) = snap(bad);
        let message = value["detail"]["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("handoff_until_invalid"),
            "{bad}: {value}"
        );
    }
    let (_, value) = snap("2020-01-01");
    let message = value["detail"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("handoff_until_past"), "{value}");
    // Free text and a future date pass the checks and stop at the config.
    for fine in ["after the audit", "2099-12-20"] {
        let (_, value) = snap(fine);
        let message = value["detail"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("not configured"), "{fine}: {value}");
    }
}

#[test]
fn sleep_refuses_a_past_until_before_config() {
    Fixture::new().assert_refused(
        &[
            "sleep",
            "--role",
            "r",
            "--session",
            "s",
            "--item",
            "a",
            "--status",
            "unhandled",
            "--until",
            "2020-01-01",
        ],
        "handoff_until_past",
    );
}

#[test]
fn a_session_is_trimmed_bounded_and_clean_and_a_role_is_ignored() {
    let f = Fixture::new();
    let long = "r".repeat(129);
    f.assert_refused(
        &["snap", "--role", "r", "--session", &long],
        "handoff_session_too_long",
    );
    f.assert_refused(&["sleep", "--session", "a\nb"], "handoff_control_chars");
    f.assert_refused(
        &["handoff", "adopt", "00112233:0", "--session", "a\tb"],
        "handoff_control_chars",
    );
    f.assert_refused(
        &["handoff", "drop", "00112233:0", "--session", &long],
        "handoff_session_too_long",
    );
    // Surrounding blanks are trimmed, not refused: it reaches the config.
    f.assert_unconfigured(&["snap", "--role", " r ", "--session", "  s1  "]);
    // Exactly 128 bytes is fine.
    f.assert_unconfigured(&["snap", "--session", &"r".repeat(128)]);
    // An old command that still names a role is never refused for it.
    f.assert_unconfigured(&["snap", "--role", &long, "--session", "s1"]);
}

#[test]
fn sleep_needs_one_status_per_item() {
    let f = Fixture::new();
    f.assert_refused(
        &[
            "sleep",
            "--role",
            "r",
            "--session",
            "s1",
            "--item",
            "one",
            "--item",
            "two",
            "--status",
            "done",
        ],
        "handoff_status_mismatch",
    );
    f.assert_refused(
        &["sleep", "--role", "r", "--session", "s1", "--item", "one"],
        "handoff_status_mismatch",
    );
    // A status word outside the four is a clap value error.
    let (_, value) = f.run(&[
        "sleep",
        "--role",
        "r",
        "--session",
        "s1",
        "--item",
        "one",
        "--status",
        "finished",
    ]);
    assert_eq!(value["error"], "invalid_argument", "{value}");
    // The right shape parses and stops at the config, like every other verb.
    f.assert_unconfigured(&[
        "sleep",
        "--role",
        "r",
        "--session",
        "s1",
        "--item",
        "done item",
        "--status",
        "done",
        "--item",
        "open item",
        "--status",
        "unhandled",
        "--why",
        "",
        "--why",
        "ran out of budget",
    ]);
    f.assert_unconfigured(&["handoff", "list"]);
    f.assert_unconfigured(&["handoff", "list", "--all", "-f", "lean"]);
    f.assert_unconfigured(&["handoff", "list", "--role", "integrator"]);
    f.assert_unconfigured(&["handoff", "adopt", "0011223344556677:0", "--session", "s2"]);
    f.assert_unconfigured(&["handoff", "drop", "0011223344556677:0", "--why", "moot"]);
    // An id without an index is a handoff refusal, before the config.
    f.assert_refused(
        &["handoff", "adopt", "00112233", "--session", "s2"],
        "handoff_id_invalid",
    );
    f.assert_refused(&["handoff", "drop", "short:0"], "handoff_id_too_short");
    // A blank --session on adopt is the store's own refusal.
    f.assert_refused(
        &["handoff", "adopt", "00112233:0", "--session", " "],
        "handoff_session_empty",
    );
    // A too-long --why on drop is bounded.
    let why = "y".repeat(201);
    f.assert_refused(
        &["handoff", "drop", "00112233:0", "--why", &why],
        "handoff_why_too_long",
    );
}

#[test]
fn the_usage_row_names_the_verb_and_item_count_never_item_text() {
    let f = Fixture::new();
    // The commands stop at the missing config, so a row was recorded for each.
    f.assert_unconfigured(&[
        "snap",
        "--role",
        "integrator",
        "--session",
        "s1",
        "--item",
        "SECRET SNAPSHOT TEXT",
        "--probe",
        "cort status",
    ]);
    f.assert_unconfigured(&[
        "sleep",
        "--role",
        "integrator",
        "--session",
        "s1",
        "--item",
        "SECRET SLEEP TEXT",
        "--status",
        "handed_over",
    ]);
    let db = rusqlite::Connection::open(f.cache.join("usage.db")).unwrap();
    let rows: Vec<(String, String)> = db
        .prepare("SELECT command, args_summary FROM command_log WHERE command IN ('snap','sleep') ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, "snap");
    assert_eq!(rows[1].0, "sleep");
    for (command, summary) in &rows {
        assert!(summary.contains("\"verb\""), "{command}: {summary}");
        assert!(!summary.contains("SECRET"), "{command}: {summary}");
        assert!(!summary.contains("cort status"), "{command}: {summary}");
    }
    assert!(rows[0].1.contains("\"items\":1"), "{}", rows[0].1);
    assert!(rows[1].1.contains("\"items\":1"), "{}", rows[1].1);
}

#[test]
fn the_usage_row_of_adopt_and_drop_never_holds_why_or_session() {
    let f = Fixture::new();
    f.assert_unconfigured(&[
        "handoff",
        "adopt",
        "0011223344556677:0",
        "--session",
        "SECRET-SESSION-ADOPT",
    ]);
    f.assert_unconfigured(&[
        "handoff",
        "drop",
        "0011223344556677:0",
        "--why",
        "SECRET WHY",
        "--session",
        "SECRET-SESSION-DROP",
    ]);
    let db = rusqlite::Connection::open(f.cache.join("usage.db")).unwrap();
    let rows: Vec<String> = db
        .prepare("SELECT args_summary FROM command_log WHERE command = 'handoff' ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].contains("\"verb\":\"adopt\""), "{}", rows[0]);
    assert!(rows[1].contains("\"verb\":\"drop\""), "{}", rows[1]);
    for row in &rows {
        for secret in ["SECRET", "--why", "--session", "0011223344556677"] {
            assert!(!row.contains(secret), "{secret} in {row}");
        }
    }
}

#[test]
fn note_checks_its_arguments_before_the_config() {
    let f = Fixture::new();
    let mut many = vec!["handoff", "note"];
    for _ in 0..51 {
        many.extend(["--session", "s"]);
    }
    f.assert_refused(&many, "handoff_too_many_sessions");
    f.assert_refused(
        &["handoff", "note", "--session", " "],
        "handoff_session_empty",
    );
    for args in [
        vec!["handoff", "note"],
        vec!["handoff", "note", "--session", "s", "--timeout-ms", "10001"],
        vec!["handoff", "note", "--session", "s"],
    ] {
        let (output, value) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert!(value["error"].is_string(), "{args:?}: {value}");
        assert!(value["notes"].is_null(), "{args:?}: {value}");
    }
}
