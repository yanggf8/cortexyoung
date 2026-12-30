//! `cort wake` at the command line, with no network: the memory database is never
//! configured, so every verb that gets past its own argument checks stops at the config --
//! and the checks that need no network (a bad name, a bad `--expect` regex) refuse before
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
        self.run_with(args, &[])
    }

    fn run_with(&self, args: &[&str], envs: &[(&str, &str)]) -> (Output, Value) {
        let output = Command::new(env!("CARGO_BIN_EXE_cort"))
            .current_dir(&self.repo)
            .env("CORT_MEMORY_DIR", &self.memory)
            .env("CORT_CACHE_DIR", &self.cache)
            .env("HOME", &self.home)
            .env_remove("CORT_MEMORY_PROJECT")
            .env_remove("CLAUDECAT_MEMORY_PROJECT")
            // The tmux session the tests themselves run in is not theirs.
            .env_remove("TMUX_PANE")
            .envs(envs.iter().copied())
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
        assert_eq!(value["error"], "memory_error", "{args:?}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("not configured"), "{args:?}: {message}");
    }
}

#[test]
fn wake_help_lists_the_verbs() {
    let f = Fixture::new();
    for args in [
        vec!["wake", "--help"],
        vec!["wake", "-h"],
        vec!["wake", "help"],
    ] {
        let (output, value) = f.run(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(value["usage"], "cort wake <command> [options]");
        let mut verbs: Vec<&str> = value["commands"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        verbs.sort();
        assert_eq!(
            verbs,
            [
                "check",
                "check add",
                "check bind",
                "check list",
                "check remove",
                "run-checks",
                "trust"
            ],
            "{args:?}"
        );
        let add = value["commands"]["check add"].as_str().unwrap();
        for flag in [
            "--probe",
            "--expect",
            "--if-missing",
            "--seat",
            "--anywhere",
            "--harness",
            "--root",
            "--format",
        ] {
            assert!(add.contains(flag), "{add} lacks {flag}");
        }
        for verb in ["check add", "check list", "run-checks"] {
            let line = value["commands"][verb].as_str().unwrap();
            assert!(!line.contains("--role"), "{line}");
        }
        let remove = value["commands"]["check remove"].as_str().unwrap();
        assert!(remove.contains("<NAME>"), "{remove}");
        let trust = value["commands"]["trust"].as_str().unwrap();
        assert!(
            trust.contains("ALL-LISTED") || trust.contains("all-listed"),
            "{trust}"
        );
    }
    let (_, value) = f.run(&["wake", "check", "--help"]);
    let keys: Vec<&String> = value["commands"].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "check",
            "check add",
            "check bind",
            "check list",
            "check remove"
        ]
    );
    assert!(!f.cache.exists(), "--help must not touch the cache");
}

#[test]
fn top_level_usage_lists_wake() {
    let f = Fixture::new();
    let (output, value) = f.run(&["--help"]);
    assert!(output.status.success());
    let line = value["commands"]["wake"].as_str().unwrap();
    for verb in ["check", "trust", "run-checks"] {
        assert!(line.contains(verb), "{line}");
    }
    assert!(line.contains("cort wake --help"), "{line}");
    let (_, value) = f.run(&["nonsense"]);
    assert!(value["detail"]["known"]
        .as_array()
        .unwrap()
        .contains(&json!("wake")));
}

#[test]
fn bare_wake_validates_args_before_config_and_records_safe_usage_row() {
    let f = Fixture::new();
    // Valid bare `cort wake` variants reach config (both json and lean).
    f.assert_unconfigured(&["wake"]);
    f.assert_unconfigured(&["wake", "-f", "lean"]);
    f.assert_unconfigured(&[
        "wake",
        "--session",
        "SECRET-CLI-SESSION",
        "--source",
        "compact",
    ]);
    // The brief takes no role: an unknown argument, refused before config and never recorded.
    for args in [
        &["wake", "--role", "secret-role"][..],
        &["wake", "--role", "secret-role", "--claim"],
    ] {
        let (output, value) = f.run(args);
        assert!(!output.status.success());
        assert_eq!(value["error"], "invalid_argument", "{value}");
    }
    let db = String::from_utf8_lossy(&fs::read(f.cache.join("usage.db")).unwrap()).into_owned();
    assert!(db.contains("\"verb\":\"brief\""), "{db}");
    for secret in ["SECRET-CLI-SESSION", "secret-role"] {
        assert!(!db.contains(secret), "{secret} leaked into usage.db");
    }
}

#[test]
fn bad_name_and_bad_regex_refused_before_the_config() {
    let f = Fixture::new();
    let (_, value) = f.run(&["wake", "check", "add", "Bad Name", "--probe", "true"]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("wake_check_name_invalid"), "{value}");
    let (_, value) = f.run(&[
        "wake", "check", "add", "ok-name", "--probe", "x", "--expect", "([",
    ]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("wake_check_expect_invalid"), "{value}");
    let (_, value) = f.run(&["wake", "check", "add", "ok-name", "--probe", ""]);
    let message = value["detail"]["message"].as_str().unwrap();
    assert!(message.starts_with("wake_check_probe_empty"), "{value}");
}

#[test]
fn verbs_without_a_config_report_memory_config_error() {
    let f = Fixture::new();
    f.assert_unconfigured(&[
        "wake",
        "check",
        "add",
        "nuc-online",
        "--probe",
        "ping -c1 nuc",
        "--anywhere",
    ]);
    f.assert_unconfigured(&[
        "wake",
        "check",
        "add",
        "nuc-online",
        "--probe",
        "ping -c1 nuc",
        "--expect",
        "bytes from",
        "--if-missing",
        "start the NUC",
        "--seat",
        "nuc/main",
        "--harness",
        "codex",
    ]);
    f.assert_unconfigured(&["wake", "check", "bind", "nuc-online", "--anywhere"]);
    f.assert_unconfigured(&["wake", "check", "bind", "nuc-online", "--seat", "nuc/main"]);
    f.assert_unconfigured(&["wake", "check", "remove", "nuc-online"]);
    f.assert_unconfigured(&["wake", "check", "list"]);
    f.assert_unconfigured(&["wake", "check", "list", "-f", "lean"]);
    f.assert_unconfigured(&["wake", "trust", "all-listed"]);
    f.assert_unconfigured(&["wake", "trust", "b5bea41b6c62"]);
    f.assert_unconfigured(&["wake", "run-checks"]);
    f.assert_unconfigured(&["wake", "run-checks", "-f", "lean"]);
    // A bad seat shape is refused from the arguments alone, like a bad name.
    for args in [
        &[
            "wake", "check", "add", "ok-name", "--probe", "true", "--seat", "main",
        ][..],
        &["wake", "check", "bind", "ok-name", "--seat", "main"],
    ] {
        let (_, value) = f.run(args);
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.starts_with("wake_check_seat_invalid"), "{value}");
    }
    // Roles are gone from the check verbs, and the two targets exclude each other.
    for args in [
        &["wake", "check", "list", "--role", "coordinator"][..],
        &["wake", "run-checks", "--role", "coordinator"],
        &[
            "wake",
            "check",
            "add",
            "ok-name",
            "--probe",
            "true",
            "--role",
            "coordinator",
        ],
        &[
            "wake",
            "check",
            "bind",
            "ok-name",
            "--anywhere",
            "--seat",
            "nuc/main",
        ],
    ] {
        let (output, value) = f.run(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(!value.to_string().contains("not configured"), "{value}");
    }
}

/// With neither flag the seat is this tmux session's; outside tmux that is a refusal before
/// the config is read, so nothing can have been written.
#[cfg(unix)]
#[test]
fn a_check_needs_a_tmux_session_or_a_flag() {
    let f = Fixture::new();
    let add = ["wake", "check", "add", "nuc-online", "--probe", "true"];
    let bind = ["wake", "check", "bind", "nuc-online"];
    let tmux_dir = f.home.join("tmux-bin");
    fs::create_dir(&tmux_dir).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_fake_tmux"), tmux_dir.join("tmux")).unwrap();
    let path = std::env::join_paths(std::iter::once(tmux_dir).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    for args in [&add[..], &bind[..]] {
        let (output, value) = f.run(args);
        assert!(!output.status.success());
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.starts_with("wake_check_no_seat"), "{value}");
        assert!(message.contains("nothing was written"), "{value}");
        let (_, value) = f.run_with(
            args,
            &[
                ("PATH", path.to_str().unwrap()),
                ("TMUX_PANE", "%1"),
                ("FAKE_TMUX_TARGET", "main:claude"),
            ],
        );
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("not configured"), "{value}");
    }
}

#[test]
fn usage_row_names_the_verb_and_never_the_probe_text() {
    let f = Fixture::new();
    let secret = "zebra-quokka private probe words";
    for args in [
        vec![
            "wake",
            "check",
            "add",
            "sensitive-check-name",
            "--probe",
            secret,
            "--expect",
            "sensitive-expect-pattern",
            "--if-missing",
            "zebra-if-missing",
            "--seat",
            "zebra-host/quokka-seat",
        ],
        vec![
            "wake",
            "check",
            "bind",
            "sensitive-check-name",
            "--anywhere",
        ],
        vec!["wake", "run-checks"],
        vec!["wake", "trust", "all-listed"],
        vec!["wake", "check", "list"],
        vec!["wake", "check", "remove", "nuc-online"],
    ] {
        let (output, _) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
    }
    let db = String::from_utf8_lossy(&fs::read(f.cache.join("usage.db")).unwrap()).into_owned();
    assert!(db.contains("wake"), "wake rows must be recorded");
    for verb in [
        "check-add",
        "check-bind",
        "check-remove",
        "check-list",
        "trust",
        "run-checks",
    ] {
        assert!(
            db.contains(&format!("\"verb\":\"{verb}\"")),
            "{verb} not recorded"
        );
    }
    for word in [
        "zebra",
        "quokka",
        "sensitive-check-name",
        "sensitive-expect-pattern",
    ] {
        assert!(!db.contains(word), "{word} leaked into usage.db");
    }
}

#[test]
fn wake_help_offers_no_role_option() {
    let f = Fixture::new();
    let (output, value) = f.run(&["wake", "--help"]);
    assert!(output.status.success());
    assert!(!value["note"].as_str().unwrap().contains("--claim"));
    let (_, value) = f.run(&["--help"]);
    for command in ["wake", "snap", "sleep"] {
        let line = value["commands"][command].as_str().unwrap();
        assert!(!line.contains("--role"), "{line}");
        assert!(!line.contains("--claim"), "{line}");
    }
}

/// The PreToolUse hook spawns this to refresh the local AFK snapshot, so no path of it may
/// print or fail.
#[test]
fn background_afk_status_prints_nothing_and_exits_zero_on_every_path() {
    let f = Fixture::new();
    for args in [
        vec!["afk", "status", "--background"],
        vec!["afk", "status", "--background", "--no-such-flag"],
        vec!["afk", "status", "--background", "-f", "xml"],
        vec!["afk", "status", "--background", "--help"],
    ] {
        let (output, _) = f.run(&args);
        assert!(output.status.success(), "{args:?}: {}", output.status);
        assert!(output.stdout.is_empty(), "{args:?}: stdout not empty");
        assert!(output.stderr.is_empty(), "{args:?}: stderr not empty");
    }
    let (output, value) = f.run(&["afk", "status"]);
    assert!(!output.status.success());
    assert_eq!(value["error"], "memory_error", "{value}");
    // The bare flag only: a value is an ordinary argument error.
    let (output, value) = f.run(&["afk", "status", "--background=false"]);
    assert!(!output.status.success());
    assert_eq!(value["error"], "invalid_argument", "{value}");
}

/// `cort role` was removed: it fails like any word cort does not know, and no usage lists it.
#[test]
fn role_is_an_unknown_command() {
    let f = Fixture::new();
    for args in [&["role"][..], &["role", "who"], &["role", "claim", "dev"]] {
        let (output, value) = f.run(args);
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(value["error"], "unknown_command", "{args:?}: {value}");
        assert_eq!(value["detail"]["command"], "role");
        let known = value["detail"]["known"].as_array().unwrap();
        assert!(!known.contains(&json!("role")), "{value}");
    }
    let (_, value) = f.run(&["--help"]);
    assert!(value["commands"].get("role").is_none(), "{value}");
}
