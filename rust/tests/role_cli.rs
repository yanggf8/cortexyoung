//! `cort role` at the command line, with no network: the memory database is never configured,
//! so a read that gets past its own argument checks stops at the config, and every write verb
//! answers `role_disabled` before anything is read.

use serde_json::Value;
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
            .env_remove("CORT_ACCOUNT")
            .env_remove("CLAUDE_CONFIG_DIR")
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
fn role_help_lists_only_the_reads() {
    let f = Fixture::new();
    for args in [
        vec!["role", "--help"],
        vec!["role", "-h"],
        vec!["role", "help"],
    ] {
        let (output, value) = f.run(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(value["usage"], "cort role <command> [options]");
        let mut verbs: Vec<&str> = value["commands"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        verbs.sort();
        assert_eq!(verbs, ["show", "who"], "{args:?}");
        assert!(value["note"].as_str().unwrap().contains("role_disabled"));
    }
    assert!(!f.cache.exists(), "--help must not touch the cache");
    let (_, value) = f.run(&["--help"]);
    let line = value["commands"]["role"].as_str().unwrap();
    assert!(line.contains("<who|show>"), "{line}");
}

/// Claude-code #11407 step 4: a role can no longer be written, whatever the arguments are and
/// whether or not a database is configured.
#[test]
fn every_role_write_answers_role_disabled() {
    let f = Fixture::new();
    for args in [
        vec!["role", "define", "dev", "--duties", "zebra duties"],
        vec!["role", "undefine", "dev", "--as", "human"],
        vec!["role", "assign", "dev", "--host", "zebra-host"],
        vec!["role", "unassign", "dev", "--host", "zebra-host"],
        vec!["role", "claim", "dev", "--as", "agent-proposal"],
        vec!["role", "release", "dev", "--session", "zebra-session"],
        vec!["role", "renew", "--session", "zebra-session"],
        // What an older cort's hook spawned.
        vec![
            "role",
            "renew",
            "--background",
            "--session",
            "zebra-session",
        ],
        // Arguments no version took answer the same.
        vec!["role", "claim"],
        vec!["role", "claim", "Bad_Name", "--no-such-flag"],
        vec!["wake", "--role", "dev", "--claim"],
        vec!["wake", "--role", "dev"],
        vec!["wake", "--claim"],
    ] {
        let (output, value) = f.run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(value["error"], "role_disabled", "{args:?}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.contains("wrote nothing"), "{message}");
        assert!(message.contains("cort role who"), "{message}");
    }
    // The two reads that still ship leave the same verb-only row.
    f.run(&["role", "who"]);
    f.run(&["role", "show", "zebra-role"]);
    let db = fs::read(f.cache.join("usage.db")).unwrap();
    let bytes = String::from_utf8_lossy(&db);
    for verb in [
        "define", "undefine", "assign", "unassign", "claim", "release", "renew", "who", "show",
    ] {
        assert!(bytes.contains(&format!("\"verb\":\"{verb}\"")), "{verb}");
    }
    assert!(!bytes.contains("zebra"), "leaked into usage.db");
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

#[test]
fn an_invalid_role_name_is_refused_before_the_config() {
    let f = Fixture::new();
    for bad in ["Bad_Name", "中文", &"x".repeat(41)] {
        let (output, value) = f.run(&["role", "show", bad]);
        assert!(!output.status.success(), "{bad}");
        assert_eq!(value["error"], "memory_error", "{bad}: {value}");
        let message = value["detail"]["message"].as_str().unwrap();
        assert!(message.starts_with("role_name_invalid"), "{bad}: {value}");
    }
}

#[test]
fn unconfigured_reads_report_the_memory_config_error() {
    let f = Fixture::new();
    f.assert_unconfigured(&["role", "show"]);
    f.assert_unconfigured(&["role", "show", "coordinator"]);
    f.assert_unconfigured(&["role", "who"]);
    f.assert_unconfigured(&["role", "who", "-f", "json"]);
    f.assert_unconfigured(&["role", "who", "--format", "json"]);
    f.assert_unconfigured(&["role", "who", "-f", "lean"]);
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
